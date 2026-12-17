// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Which revision of the source branch a merge takes in, where its local and remote latest differ.

use std::sync::Arc;

use lore_base::error::NotAuthorized;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::branch::merge::resolve_merge_source;
use lore_revision::branch::store_latest;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::write_state_revision;
use lore_transport::ProtocolError;

use crate::helper::setup_test_execution;
use crate::immutable::serving::Serving;
use crate::immutable::serving::serving_remote;
use crate::paged_remote::ClientStores;
use crate::paged_remote::PagedRemote;
use crate::paged_remote::client_on_storage;
use crate::paged_remote::client_stores;

/// The branch a merge takes a revision of.
fn source() -> BranchId {
    BranchId::from([7; 16])
}

/// A branch other than [`source`].
fn other() -> BranchId {
    BranchId::from([8; 16])
}

/// A client on `stores` whose [`source`] branch has `local` as its local latest and `remote` as
/// its remote latest, reading revisions it lacks from `storage`.
async fn client_with_latest(
    stores: &ClientStores,
    local: Hash,
    remote: Hash,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
) -> Arc<RepositoryContext> {
    store_latest(
        stores.writer.clone(),
        source(),
        Hash::default(),
        local,
        BranchLatestStatus::Divergent,
    )
    .await
    .expect("stores the local latest");
    client_on_storage(
        stores,
        Arc::new(PagedRemote::new(source(), remote)),
        storage,
    )
}

/// Two revisions numbered 1 on lines of their own, so that neither holds the other.
async fn unrelated(stores: &ClientStores) -> (Hash, Hash) {
    (
        write_state_revision(&stores.writer, Hash::default(), 1, Hash::from([1; 32])).await,
        write_state_revision(&stores.writer, Hash::default(), 1, Hash::from([2; 32])).await,
    )
}

/// A merge from another branch, where neither the local nor the remote latest holds the other,
/// fails as divergent.
#[tokio::test]
async fn a_merge_from_another_branch_of_unrelated_latest_revisions_fails_as_divergent() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = client_stores().await;
            let (local, remote) = unrelated(&stores).await;
            let client = client_with_latest(&stores, local, remote, Vec::new()).await;

            let resolved = resolve_merge_source(&client, source(), other(), Hash::default()).await;

            let err = resolved.err().expect("the merge fails");
            assert!(err.is_divergent(), "{err:?}");
        })
        .await;
}

/// A merge into the source branch itself, where neither the local nor the remote latest holds the
/// other, takes the remote latest.
#[tokio::test]
async fn a_merge_into_the_source_branch_of_unrelated_latest_revisions_takes_the_remote_latest() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = client_stores().await;
            let (local, remote) = unrelated(&stores).await;
            let client = client_with_latest(&stores, local, remote, Vec::new()).await;

            let resolved = resolve_merge_source(&client, source(), source(), local).await;

            let taken = resolved.expect("the merge takes a revision");
            assert_eq!(taken.revision, remote);
        })
        .await;
}

/// A merge from another branch, where the read of a revision on the remote latest's history fails
/// and the local latest does not hold the remote latest, fails with the read's error.
#[tokio::test]
async fn a_failed_read_of_the_remote_latest_history_fails_the_merge_with_its_error() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = client_stores().await;
            let remote_only = client_stores().await.writer;
            let unread =
                write_state_revision(&remote_only, Hash::default(), 2, Hash::default()).await;
            let local =
                write_state_revision(&stores.writer, Hash::default(), 1, Hash::default()).await;
            let remote = write_state_revision(&stores.writer, unread, 3, Hash::default()).await;
            let storage = serving_remote(
                &remote_only,
                Serving::refusing(ProtocolError::from(NotAuthorized)),
            );
            let client = client_with_latest(&stores, local, remote, vec![storage]).await;

            let resolved = resolve_merge_source(&client, source(), other(), Hash::default()).await;

            let err = resolved.err().expect("the merge fails");
            assert!(err.is_not_authorized(), "{err:?}");
        })
        .await;
}
