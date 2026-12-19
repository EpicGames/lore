// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A remote that serves the repository of an instance this process holds open, for the sweeps of
//! the clone call.

use std::path::Path;
use std::sync::Arc;
use std::sync::Weak;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::error::Disconnected;
use lore_base::error::NotFound;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_base::types::Scope;
use lore_base::types::VerifyResult;
use lore_revision::branch;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_storage::StoreError;
use lore_transport::Admin;
use lore_transport::BranchListResponse;
use lore_transport::BranchPushError;
use lore_transport::BranchPushResponse;
use lore_transport::BranchQueryResponse;
use lore_transport::BranchRecord;
use lore_transport::Connection;
use lore_transport::Environment;
use lore_transport::Lock;
use lore_transport::MetadataSetResult;
use lore_transport::Protocol;
use lore_transport::ProtocolError;
use lore_transport::Repository;
use lore_transport::RepositoryData;
use lore_transport::RepositoryRenameError;
use lore_transport::Revision;
use lore_transport::RevisionListResponse;
use lore_transport::RevisionListStart;
use lore_transport::ScopeLookup;
use lore_transport::ScopeQuery;
use lore_transport::ScopeRequestError;
use lore_transport::Storage;
use lore_transport::SuppliedCredentials;
use lore_transport::auth::AuthEndpoint;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::test_util::held_protocol::Unauthenticated;
use lore_transport::test_util::held_protocol::register_scheme;

/// What a [`Served`] remote knows of the repository it serves: its id, name and metadata, and its
/// default branch with that branch's latest revision and metadata.
#[derive(Clone, Copy)]
pub(crate) struct ServedRecords {
    pub(crate) repository: RepositoryId,
    pub(crate) metadata: Hash,
    pub(crate) branch: BranchId,
    pub(crate) latest: Hash,
    pub(crate) branch_metadata: Hash,
}

/// A remote whose server advertises no authentication and serves the repository of `source`, an
/// instance this process holds open: its repository service answers a query of the repository's
/// name or id, its revision service a query of the default branch, by id or name, and its storage
/// service what the source's stores hold. It takes each put and keeps nothing, and answers a query
/// as holding no address asked for.
pub(crate) struct Served {
    source: Arc<RepositoryContext>,
    name: String,
    records: ServedRecords,
}

impl Served {
    /// The records the remote serves.
    pub(crate) fn records(&self) -> ServedRecords {
        self.records
    }

    /// What the source's stores hold at `address`, `NotFound` where they hold nothing.
    async fn serve(&self, address: Address) -> Result<(Fragment, Bytes), ProtocolError> {
        let stored = self
            .source
            .immutable_store()
            .get(self.source.id, address)
            .await
            .map_err(|err| match err {
                StoreError::AddressNotFound(_) => ProtocolError::from(NotFound),
                err => ProtocolError::internal(err.to_string()),
            })?;
        let payload = stored
            .payload
            .ok_or_else(|| ProtocolError::internal("the source holds no payload"))?;
        Ok((stored.fragment, payload))
    }

    /// The default branch's record.
    fn branch_record(&self) -> BranchRecord {
        BranchRecord {
            id: self.records.branch,
            name: branch::DEFAULT_DEFAULT_NAME.to_owned(),
            latest: self.records.latest,
            metadata: self.records.branch_metadata,
            ..BranchRecord::default()
        }
    }

    /// The repository's answer to a query.
    fn repository_data(&self) -> RepositoryData {
        RepositoryData {
            id: self.records.repository,
            name: self.name.clone(),
            metadata: self.records.metadata,
        }
    }
}

/// The refusal of a request the served remote does not serve.
fn not_served() -> ProtocolError {
    ProtocolError::internal("the served remote doesn't serve this request")
}

/// The served remote, registered under a scheme of its own, and the URL of its repository.
pub(crate) struct ServedRemote {
    pub(crate) served: Arc<Served>,
    pub(crate) url: String,
}

/// A remote serving the repository of the instance at `source`, which the call opens and holds
/// open, as [`Served`] describes, and named `name` on it.
pub(crate) async fn serve(source: &Path, name: &str) -> ServedRemote {
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let served = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async {
            let context = repository::load_and_connect(source, RepositoryAccess::ReadOnly)
                .await
                .expect("open the source");
            let metadata = repository::metadata_hash(context.clone())
                .await
                .expect("the source's metadata");
            let described = repository::metadata(context.clone(), metadata)
                .await
                .expect("the source's metadata");
            let branch = described.default_branch;
            let latest = branch::load_latest(context.clone(), branch)
                .await
                .expect("the source's latest");
            let branch_metadata = branch::metadata_hash(context.clone(), branch)
                .await
                .expect("the default branch's metadata");
            Arc::new(Served {
                records: ServedRecords {
                    repository: context.id,
                    metadata,
                    branch,
                    latest,
                    branch_metadata,
                },
                source: context,
                name: name.to_owned(),
            })
        })
        .await;
    let scheme = register_scheme(Arc::new(ServedProtocol(served.clone())));
    ServedRemote {
        served,
        url: format!("{scheme}://remote.invalid/{name}"),
    }
}

/// The protocol of a [`Served`] remote.
struct ServedProtocol(Arc<Served>);

#[async_trait]
impl Protocol for ServedProtocol {
    async fn storage(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        partition: Partition,
        _: usize,
        _: &Arc<SuppliedCredentials>,
        _: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError> {
        if partition != self.0.records.repository && !partition.is_zero() {
            return Err(Disconnected.into());
        }
        Ok(self.0.clone())
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        repository: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        if repository != self.0.records.repository {
            return Err(Disconnected.into());
        }
        Ok(self.0.clone())
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        Ok(self.0.clone())
    }

    async fn admin(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Admin>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn lock(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Lock>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn environment(
        &self,
        _: Weak<Connection>,
        _: &str,
    ) -> Result<Arc<dyn Environment>, ProtocolError> {
        Ok(Arc::new(Unauthenticated))
    }
}

#[async_trait]
impl Repository for Served {
    async fn create(
        &self,
        _: RepositoryId,
        _: &str,
        _: &str,
        _: Context,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        Err(not_served())
    }

    async fn delete(&self, _: RepositoryId) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn rename(&self, _: RepositoryId, _: &str) -> Result<(), RepositoryRenameError> {
        Err(not_served().into())
    }

    async fn query(
        &self,
        id: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        if id == Some(self.records.repository) || name == Some(self.name.as_str()) {
            Ok(self.repository_data())
        } else {
            Err(NotFound.into())
        }
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        Ok(vec![self.repository_data()])
    }

    async fn metadata_get(&self, _: RepositoryId) -> Result<Hash, ProtocolError> {
        Ok(self.records.metadata)
    }

    async fn metadata_set(
        &self,
        _: RepositoryId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(not_served())
    }

    async fn scope_create(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_get(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_get_counted(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_rename(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_archive(&self, _: RepositoryId, _: ScopeId) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_purge(&self, _: RepositoryId, _: ScopeId) -> Result<(), ScopeRequestError> {
        Err(not_served().into())
    }
}

#[async_trait]
impl Revision for Served {
    async fn branch_create(
        &self,
        _: BranchId,
        _: &str,
        _: &str,
        _: &str,
        _: &[BranchPoint],
        _: Option<ScopeId>,
    ) -> Result<BranchRecord, ProtocolError> {
        Err(not_served())
    }

    async fn branch_delete(&self, _: BranchId) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn branch_query(
        &self,
        id: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        if id == Some(self.records.branch) || name == Some(branch::DEFAULT_DEFAULT_NAME) {
            Ok(self.branch_record())
        } else {
            Err(NotFound.into())
        }
    }

    async fn branch_push(
        &self,
        _: BranchId,
        _: Hash,
        _: bool,
        _: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        Err(not_served().into())
    }

    async fn branch_list(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        Err(not_served())
    }

    async fn revision_list(
        &self,
        _: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        Err(not_served())
    }

    async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError> {
        if branch == self.records.branch {
            Ok(self.records.branch_metadata)
        } else {
            Err(NotFound.into())
        }
    }

    async fn branch_metadata_set(
        &self,
        _: BranchId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(not_served())
    }
}

#[async_trait]
impl Storage for Served {
    async fn session_start(&self, _: Partition, _: &str) -> Result<u32, ProtocolError> {
        Ok(1)
    }

    async fn session_stop(&self, _: u32) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get(&self, _: u32, address: &Address) -> Result<(Fragment, Bytes), ProtocolError> {
        self.serve(*address).await
    }

    async fn put(
        &self,
        _: u32,
        _: Address,
        _: Fragment,
        _: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn query(&self, _: u32, addresses: &[Address]) -> Result<Bytes, ProtocolError> {
        Ok(Bytes::from(vec![1; addresses.len()]))
    }

    async fn verify(&self, _: u32, _: &Address, _: bool) -> Result<VerifyResult, ProtocolError> {
        Err(not_served())
    }

    async fn copy(
        &self,
        _: u32,
        _: Partition,
        _: Address,
        _: Context,
    ) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn mutable_load(&self, _: u32, _: &Hash, _: KeyType) -> Result<Hash, ProtocolError> {
        Err(NotFound.into())
    }
}
