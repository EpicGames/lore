// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::RepositoryListRequest;
use lore_server::grpc::repository::v1::repository_list::*;
use lore_storage::StoreError;
use rand::random;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Status;

use crate::grpc::repository::failed_reads::List;
use crate::grpc::repository::failed_reads::check_a_failed_read_fails_the_list;
use crate::grpc::repository::failed_reads::check_only_an_unusable_record_is_left_out;
use crate::log_capture::CapturedLogs;
use crate::store::test_support::FailingLoadStore;
use crate::store::test_support::test_store_create;
use crate::util::test_support::FixedCatalog;

async fn list(list: List) -> Result<Vec<String>, Status> {
    let entries = handler(
        Request::new(RepositoryListRequest::default()),
        list.catalog,
        Duration::from_secs(10),
        list.immutable_store,
        list.mutable_store,
    )
    .await
    .expect("the handler answers a stream")
    .into_inner();
    entries
        .map(|entry| entry.map(|entry| entry.repository.expect("a repository record").name))
        .collect()
        .await
}

/// The stream ends with the failure, so a stream that ends well is never short of a repository.
#[tokio::test(start_paused = true)]
async fn a_repository_whose_metadata_fails_to_read_fails_the_listing() {
    check_a_failed_read_fails_the_list(list).await;
}

#[tokio::test]
async fn a_damaged_or_absent_record_leaves_only_its_repository_out() {
    check_only_an_unusable_record_is_left_out(list).await;
}

/// A store that fails the read of every repository is logged once, with how many failed.
#[tokio::test]
async fn a_listing_logs_the_reads_that_fail_it_once() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");
    let failing =
        FailingLoadStore::all(mutable_store, StoreError::internal("a load the test fails"));
    let (logs, _guard) = CapturedLogs::start();

    let listed = Box::pin(LORE_CONTEXT.scope(
        execution,
        list(List {
            catalog: Arc::new(FixedCatalog((0..3).map(|_| random()).collect())),
            immutable_store,
            mutable_store: failing,
        }),
    ))
    .await;
    tokio::task::yield_now().await;

    assert!(listed.is_err());
    let warnings: Vec<_> = logs
        .lines()
        .into_iter()
        .filter(|line| line["level"] == "WARN")
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["fields"]["failed"], 3);
}
