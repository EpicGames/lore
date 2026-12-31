// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::RepositoryListRequest;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_server::grpc::handlers::repository_list::*;
use rand::random;
use tonic::Request;
use tonic::Status;

use crate::grpc::repository::failed_reads::List;
use crate::grpc::repository::failed_reads::check_a_failed_read_fails_the_list;
use crate::grpc::repository::failed_reads::check_only_an_unusable_record_is_left_out;
use crate::store::test_support::check_a_failure_waits_for_the_reads_beside_it;
use crate::store::test_support::seed_metadata;
use crate::store::test_support::test_store_create;
use crate::util::test_support::FixedCatalog;

async fn list(list: List) -> Result<Vec<String>, Status> {
    let listed = handler(
        Request::new(RepositoryListRequest {}),
        list.catalog,
        Duration::from_secs(10),
        list.immutable_store,
        list.mutable_store,
    )
    .await?
    .into_inner();
    Ok(listed
        .repositories
        .into_iter()
        .map(|repository| repository.name)
        .collect())
}

#[tokio::test(start_paused = true)]
async fn a_repository_whose_metadata_fails_to_read_fails_the_listing() {
    check_a_failed_read_fails_the_list(list).await;
}

#[tokio::test]
async fn a_damaged_or_absent_record_leaves_only_its_repository_out() {
    check_only_an_unusable_record_is_left_out(list).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_listing_waits_for_the_reads_it_started() {
    let ids = [random::<RepositoryId>(), random::<RepositoryId>()];
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        for id in ids {
            seed_metadata(immutable_store.clone(), mutable_store.clone(), id, "name").await;
        }
        let [failing, held] = ids
            .map(|id| repository::mutable_key(repository::SALT_LORE, repository::METADATA, id).0);
        check_a_failure_waits_for_the_reads_beside_it(mutable_store, failing, held, |store| {
            handler(
                Request::new(RepositoryListRequest {}),
                Arc::new(FixedCatalog(ids.to_vec())),
                Duration::from_secs(10),
                immutable_store,
                store,
            )
        })
        .await;
    }))
    .await;
}
