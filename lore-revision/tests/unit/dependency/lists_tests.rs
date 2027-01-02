// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::error::Disconnected;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::dependency::DEPENDENCIES_KEY;
use lore_revision::dependency::DEPENDENCY_INLINE_THRESHOLD;
use lore_revision::dependency::DependencyData;
use lore_revision::dependency::DependencyError;
use lore_revision::dependency::lists::FileIn;
use lore_revision::dependency::lists::ListAccess;
use lore_revision::dependency::lists::keep_entries;
use lore_revision::dependency::store_dependency_data;
use lore_revision::instance::InstanceId;
use lore_revision::metadata::Metadata;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::context_with_state;
use lore_transport::ProtocolError;

use super::resolve_tests::setup_test_state;
use crate::fs::filesystem_provider::setup_test_execution;
use crate::helper::drop_fragment;
use crate::helper::in_place;
use crate::helper::warned;
use crate::paged_remote::ServedLine;
use crate::paged_remote::client_stores;

/// Metadata that no store holds is read as holding no list by a client whose remote answers that it
/// lacks it, and so is a list stored beside its metadata. Each call warns of it once. A client that is
/// offline or can't reach its remote can't tell, and fails, naming the file.
#[tokio::test]
async fn metadata_no_store_holds_has_no_lists() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let missing = Hash::hash_buffer(b"metadata no store holds");
        let (offline, state, node, on, _) = setup_test_state().await;
        let file = FileIn { tree: &state, node };
        let stores = client_stores().await;
        let branch = BranchId::from([7; 16]);
        let served = ServedLine::new(branch, 1, 0).await;
        let online = served.client(&stores, Arc::new(served.remote(&[])));
        let beside = Address {
            hash: missing,
            context: Context::default(),
        };
        let mut metadata = Metadata::new();
        metadata
            .set_address(DEPENDENCIES_KEY, beside)
            .expect("a list");
        let beside = metadata.serialize_local(online.clone()).await;
        let beside = beside.expect("Failed to store the metadata");
        for metadata in [missing, beside] {
            let access = ListAccess::new(&online);
            let reads = async { [access.at(file, metadata).await, access.at(file, metadata).await] };
            let (read, warnings) = Box::pin(warned(reads)).await;
            for lists in read {
                let [dependencies, dependents] = lists.expect("no lists");
                assert!(dependencies.is_empty() && dependents.is_empty());
            }
            assert_eq!(warnings.len(), 1, "{warnings:?}");
        }
        let mut list = DependencyData::new();
        list.add(on, &["t".repeat(DEPENDENCY_INLINE_THRESHOLD + 1).as_str()]);
        store_dependency_data(offline.clone(), &state, node, DEPENDENCIES_KEY, &list)
            .await
            .expect("Failed to store the list");
        let held = state.file_metadata_hash(offline.clone(), node).await;
        let held = held.expect("Failed to read the metadata");
        let metadata = Metadata::deserialize(offline.clone(), held).await;
        let metadata = metadata.expect("Failed to read the metadata");
        let list = metadata.get_address(DEPENDENCIES_KEY).expect("a list");
        drop_fragment(&offline, list.hash).await;
        let failed = RemoteState::Failed(ProtocolError::from(Disconnected));
        let unreachable = context_with_state(failed).await;
        for (client, metadata) in [
            (&offline, missing),
            (&offline, held),
            (&unreachable, missing),
        ] {
            let unknown = ListAccess::new(client).at(file, metadata).await;
            assert!(unknown.is_err_and(|error| error.is_not_connected()));
        }

        let unreachable = Arc::new(RepositoryContext::new_with_state(
            None,
            offline.immutable_store.clone(),
            offline.mutable_store.clone(),
            offline.id,
            InstanceId::default(),
            RemoteState::Failed(ProtocolError::from(Disconnected)),
            Arc::default(),
            None,
        ));
        let lists = ListAccess::new(&unreachable);
        // The client holds the metadata, and only the list stored beside it is out of reach.
        let list = lists.at(file, held).await.map(drop);
        let metadata = lists.any(&[(missing, file)]).await.map(drop);
        let path = state.node_path(offline.clone(), node).await;
        let path = path.expect("Failed to read the path");
        for unknown in [list, metadata] {
            let names = matches!(&unknown, Err(DependencyError::NotConnected(error)) if error.reason.contains(&path));
            assert!(names, "{unknown:?}");
        }
    }))
    .await;
}

/// A list that loses most of its entries gives back the memory they took.
#[test]
fn a_shortened_list_holds_no_more_memory_than_its_entries() {
    let mut list = DependencyData::new();
    for node in 1..=1000 {
        list.add(node, &[]);
    }
    keep_entries(&mut list, |entry| entry.node == 7);
    assert_eq!(list.len(), 1);
    assert!(list.entries.capacity() < 100, "{}", list.entries.capacity());
}
