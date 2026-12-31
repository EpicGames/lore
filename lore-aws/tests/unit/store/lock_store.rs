// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use lore_aws::aws::dynamodb::QueryOutput;
use lore_aws::aws::dynamodb::WriteOutput;
use lore_aws::aws::error::AwsCallError;
use lore_aws::aws::error::CancellationReason;
use lore_aws::aws::error::DynamoErrorCode;
use lore_aws::aws::error::ErrorPayload;
use lore_aws::aws::error::ServiceError;
use lore_aws::aws::error::TransportError;
use lore_aws::aws::item::AttributeValue;
use lore_aws::aws::item::ByteStr;
use lore_aws::aws::item::Item;
use lore_aws::aws::item::from_item;
use lore_aws::aws::item::to_item;
use lore_aws::aws_error::AwsError;
use lore_aws::dynamodb::DynamoError;
use lore_aws::dynamodb::MockDynamoDb;
use lore_aws::dynamodb::TransactWriteItem;
use lore_aws::store::lock_store::*;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::timestamp;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockData;
use lore_base::types::LockResource;
use lore_revision::lock::LockError;
use lore_revision::lock::LockQuery;
use lore_revision::lock::LockStore;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use mockall::predicate::eq;
use serde::Deserialize;
use serde::Serialize;
use time::UtcDateTime;
use uuid::Uuid;
use zerocopy::IntoBytes;

const TABLE_NAME: &str = "locks-test";

/// A failure carrying a service code and nothing else.
fn service_failure(code: DynamoErrorCode) -> DynamoError {
    AwsError::Aws(AwsCallError::service(ServiceError {
        resent: false,
        status: http::StatusCode::BAD_REQUEST,
        code,
        message: None,
        request_id: None,
        payload: ErrorPayload::None,
    }))
}

/// A cancelled transaction, with one reason per entry given.
fn transaction_canceled(reasons: Vec<CancellationReason>) -> DynamoError {
    AwsError::Aws(AwsCallError::service(ServiceError {
        resent: false,
        status: http::StatusCode::BAD_REQUEST,
        code: DynamoErrorCode::TransactionCanceledException,
        message: Some(ByteStr::from_static("exists")),
        request_id: None,
        payload: ErrorPayload::CancellationReasons(reasons),
    }))
}

/// A reason naming `code`, carrying the lock row a conditional check lost against.
fn reason_with_lock(
    code: &'static str,
    owner_id: &str,
    repository: RepositoryId,
    branch: BranchId,
    hash: Hash,
    description: &str,
) -> CancellationReason {
    let entry = LockEntry {
        description: description.to_owned(),
        branch,
        hash,
        owner_id: owner_id.to_owned(),
        repository,
        repository_branch: Bytes::from_owner([*repository.data(), *branch.data()].concat()),
        timestamp: "2025-01-23T08:50:34.491599+00:00".to_owned(),
    };

    CancellationReason {
        code: Some(ByteStr::from_static(code)),
        message: None,
        item: Some(Box::new(to_item(&entry).unwrap())),
    }
}

fn reason(code: &'static str) -> CancellationReason {
    CancellationReason {
        code: Some(ByteStr::from_static(code)),
        message: None,
        item: None,
    }
}

#[tokio::test]
async fn test_lock_resources() {
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123";
    let repository = RepositoryId::default();

    let mut dynamodb_mock = MockDynamoDb::default();
    let hash_clone = hash;

    dynamodb_mock
        .expect_transact_write_items()
        .withf(
            move |_: &Arc<str>, items: &Vec<TransactWriteItem>, _: &Uuid| {
                let [TransactWriteItem::Put(put_item)] = items.as_slice() else {
                    println!("Expected exactly one put, got {items:?}");
                    return false;
                };

                let Some(item_hash) = put_item
                    .item
                    .get(HASH_KEY)
                    .and_then(AttributeValue::as_blob)
                else {
                    println!("Missing or non-binary hash key");
                    return false;
                };

                &*put_item.table_name == TABLE_NAME && item_hash == hash_clone.as_bytes()
            },
        )
        .return_once(move |_, _, _| Ok(vec![WriteOutput::default()]));

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let resources = vec![LockResource {
        branch,
        hash,
        description: description.clone(),
    }];

    let locks = lock_store
        .lock_resources(owner_id, repository, &resources)
        .await
        .expect("LockData resources should not have failed");

    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].owner, owner_id);

    let resource = &locks[0].resource;

    assert_eq!(resource.branch, branch);
    assert_eq!(resource.hash, hash);
    assert_eq!(resource.description, description);
}

#[tokio::test]
async fn test_lock_exists() {
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123";
    let repository = RepositoryId::default();

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_transact_write_items()
        .return_once(move |_, _, _| {
            Err(transaction_canceled(vec![reason_with_lock(
                "ConditionalCheckFailed",
                "test234",
                repository,
                branch,
                hash,
                "useless",
            )]))
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let resources = vec![LockResource {
        branch,
        hash,
        description: description.clone(),
    }];

    let err = lock_store
        .lock_resources(owner_id, repository, &resources)
        .await
        .expect_err("LockData resources should have failed conditional check");

    assert!(matches!(err, LockError::LockNotOwned(_)));
}

#[tokio::test]
async fn test_storage_failure() {
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123";
    let repository = RepositoryId::default();

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_transact_write_items()
        .return_once(move |_, _, _| {
            Err(transaction_canceled(vec![reason(
                "ItemCollectionSizeLimitExceeded",
            )]))
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let resources = vec![LockResource {
        branch,
        hash,
        description: description.clone(),
    }];

    let err = lock_store
        .lock_resources(owner_id, repository, &resources)
        .await
        .expect_err("LockData resources should have thrown a service error");

    assert!(matches!(err, LockError::Internal(_)));
}

#[tokio::test]
async fn test_unlock_resources() {
    let user_id = "localuser";
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let repository = RepositoryId::default();

    let mut dynamodb_mock = MockDynamoDb::default();
    let hash_clone = hash;

    dynamodb_mock
        .expect_transact_write_items()
        .withf(
            move |_: &Arc<str>, items: &Vec<TransactWriteItem>, _: &Uuid| {
                let [TransactWriteItem::Delete(delete_item)] = items.as_slice() else {
                    println!("Expected exactly one delete, got {items:?}");
                    return false;
                };

                let Some(item_hash) = delete_item
                    .key
                    .get(HASH_KEY)
                    .and_then(AttributeValue::as_blob)
                else {
                    println!("Missing or non-binary hash key");
                    return false;
                };

                &*delete_item.table_name == TABLE_NAME && item_hash == hash_clone.as_bytes()
            },
        )
        .return_once(move |_, _, _| Ok(vec![WriteOutput::default()]));

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let resources = vec![LockResource {
        branch,
        hash,
        description: description.clone(),
    }];

    lock_store
        .unlock_resources(user_id, true, repository, &resources)
        .await
        .expect("Unlock resources should not have failed");
}

#[tokio::test]
async fn test_unlock_resources_not_locked() {
    let user_id = "localuser";
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let repository = RepositoryId::default();

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_transact_write_items()
        .return_once(move |_, _, _| {
            Err(transaction_canceled(vec![reason("ConditionalCheckFailed")]))
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let resources = vec![LockResource {
        branch,
        hash,
        description: description.clone(),
    }];

    let err = lock_store
        .unlock_resources(user_id, true, repository, &resources)
        .await
        .expect_err("Unlock resources should have failed");

    assert!(
        matches!(err, LockError::LockNotFound(_)),
        "a failed check with no row behind it is a missing lock, got {err:?}"
    );
}

#[tokio::test]
async fn test_hash_query() {
    let foo_branch: BranchId = rand::random();
    let bar_branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repository = RepositoryId::default();

    let lock_entry_foo = LockEntry {
        description: description.clone(),
        branch: foo_branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(foo_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let lock_entry_bar = LockEntry {
        description: description.clone(),
        branch: bar_branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(bar_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::Hash(hash);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Hash query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, owner_id);
    assert_eq!(locks[1].owner, owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, foo_branch);
    assert_eq!(bar_resource.branch, bar_branch);

    assert_eq!(foo_resource.hash, hash);
    assert_eq!(bar_resource.hash, hash);

    assert_eq!(foo_resource.description, description);
    assert_eq!(bar_resource.description, description);
}

#[tokio::test]
async fn test_hash_repo_query() {
    let foo_branch: BranchId = rand::random();
    let bar_branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repository = RepositoryId::default();

    let lock_entry_foo = LockEntry {
        description: description.clone(),
        branch: foo_branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(foo_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let lock_entry_bar = LockEntry {
        description: description.clone(),
        branch: bar_branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(bar_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::HashRepository(hash, repository);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Hash repo query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, owner_id);
    assert_eq!(locks[1].owner, owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, foo_branch);
    assert_eq!(bar_resource.branch, bar_branch);

    assert_eq!(foo_resource.hash, hash);
    assert_eq!(bar_resource.hash, hash);

    assert_eq!(foo_resource.description, description);
    assert_eq!(bar_resource.description, description);
}

#[tokio::test]
async fn test_hash_repo_branch_query() {
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repository = RepositoryId::default();
    let repo_branch: Vec<u8> = repository
        .data()
        .iter()
        .chain(branch.data().iter())
        .copied()
        .collect();

    let lock_entry = LockEntry {
        description: description.clone(),
        branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: Bytes::copy_from_slice(repo_branch.as_slice()),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::HashRepositoryBranch(hash, repository, branch);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![to_item(lock_entry).unwrap()]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Hash repo branch query should have succeeded");

    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].owner, owner_id);

    let resource = &locks[0].resource;

    assert_eq!(resource.branch, branch);
    assert_eq!(resource.hash, hash);
    assert_eq!(resource.description, description);
}

#[tokio::test]
async fn test_owner_query() {
    let owner_id = "test123".to_string();

    let foo_branch: BranchId = rand::random();
    let foo_description = "/my/test/file.txt".to_string();
    let foo_hash: Hash = rand::random();
    let foo_repo: RepositoryId = rand::random();

    let lock_entry_foo = LockEntry {
        description: foo_description.clone(),
        branch: foo_branch,
        hash: foo_hash,
        owner_id: owner_id.clone(),
        repository: foo_repo,
        repository_branch: foo_repo
            .data()
            .iter()
            .chain(foo_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let bar_branch: BranchId = rand::random();
    let bar_description = "/my/test2/file2.txt".to_string();
    let bar_hash: Hash = rand::random();
    let bar_repo: RepositoryId = rand::random();

    let lock_entry_bar = LockEntry {
        description: bar_description.clone(),
        branch: bar_branch,
        hash: bar_hash,
        owner_id: owner_id.clone(),
        repository: bar_repo,
        repository_branch: bar_repo
            .data()
            .iter()
            .chain(bar_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::Owner(owner_id.clone());

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Owner query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, owner_id);
    assert_eq!(locks[1].owner, owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, foo_branch);
    assert_eq!(bar_resource.branch, bar_branch);

    assert_eq!(foo_resource.hash, foo_hash);
    assert_eq!(bar_resource.hash, bar_hash);

    assert_eq!(foo_resource.description, foo_description);
    assert_eq!(bar_resource.description, bar_description);
}

#[tokio::test]
async fn test_owner_repo_query() {
    let owner_id = "test123".to_string();
    let repository = RepositoryId::default();

    let foo_branch: BranchId = rand::random();
    let foo_description = "/my/test/file.txt".to_string();
    let foo_hash: Hash = rand::random();

    let lock_entry_foo = LockEntry {
        description: foo_description.clone(),
        branch: foo_branch,
        hash: foo_hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(foo_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let bar_branch: BranchId = rand::random();
    let bar_description = "/my/test2/file2.txt".to_string();
    let bar_hash: Hash = rand::random();

    let lock_entry_bar = LockEntry {
        description: bar_description.clone(),
        branch: bar_branch,
        hash: bar_hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(bar_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::OwnerRepository(owner_id.clone(), repository);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Owner repo query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, owner_id);
    assert_eq!(locks[1].owner, owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, foo_branch);
    assert_eq!(bar_resource.branch, bar_branch);

    assert_eq!(foo_resource.hash, foo_hash);
    assert_eq!(bar_resource.hash, bar_hash);

    assert_eq!(foo_resource.description, foo_description);
    assert_eq!(bar_resource.description, bar_description);
}

#[tokio::test]
async fn test_owner_repo_branch_query() {
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repository = RepositoryId::default();
    let repo_branch: Vec<u8> = repository
        .data()
        .iter()
        .chain(branch.data().iter())
        .copied()
        .collect();

    let lock_entry = LockEntry {
        description: description.clone(),
        branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: Bytes::from_owner(repo_branch),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::OwnerRepositoryBranch(owner_id.clone(), repository, branch);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![to_item(lock_entry).unwrap()]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Owner repo branch query should have succeeded");

    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].owner, owner_id);

    let resource = &locks[0].resource;

    assert_eq!(resource.branch, branch);
    assert_eq!(resource.hash, hash);
    assert_eq!(resource.description, description);
}

#[tokio::test]
async fn test_repo_query() {
    let repository = RepositoryId::default();

    let foo_branch: BranchId = rand::random();
    let foo_description = "/my/test/file.txt".to_string();
    let foo_hash: Hash = rand::random();
    let foo_owner_id = "test123".to_string();

    let lock_entry_foo = LockEntry {
        description: foo_description.clone(),
        branch: foo_branch,
        hash: foo_hash,
        owner_id: foo_owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(foo_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let bar_branch: BranchId = rand::random();
    let bar_description = "/my/test2/file2.txt".to_string();
    let bar_hash: Hash = rand::random();
    let bar_owner_id = "test456".to_string();

    let lock_entry_bar = LockEntry {
        description: bar_description.clone(),
        branch: bar_branch,
        hash: bar_hash,
        owner_id: bar_owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(bar_branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::Repository(repository);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Repo query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, foo_owner_id);
    assert_eq!(locks[1].owner, bar_owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, foo_branch);
    assert_eq!(bar_resource.branch, bar_branch);

    assert_eq!(foo_resource.hash, foo_hash);
    assert_eq!(bar_resource.hash, bar_hash);

    assert_eq!(foo_resource.description, foo_description);
    assert_eq!(bar_resource.description, bar_description);
}

#[tokio::test]
async fn test_repo_branch_query() {
    let repository = RepositoryId::default();
    let branch: BranchId = rand::random();

    let foo_description = "/my/test/file.txt".to_string();
    let foo_hash: Hash = rand::random();
    let foo_owner_id = "test123".to_string();

    let lock_entry_foo = LockEntry {
        description: foo_description.clone(),
        branch,
        hash: foo_hash,
        owner_id: foo_owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let bar_description = "/my/test2/file2.txt".to_string();
    let bar_hash: Hash = rand::random();
    let bar_owner_id = "test456".to_string();

    let lock_entry_bar = LockEntry {
        description: bar_description.clone(),
        branch,
        hash: bar_hash,
        owner_id: bar_owner_id.clone(),
        repository,
        repository_branch: repository
            .data()
            .iter()
            .chain(branch.data().iter())
            .copied()
            .collect(),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::RepositoryBranch(repository, branch);

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![
                    to_item(lock_entry_foo).unwrap(),
                    to_item(lock_entry_bar).unwrap(),
                ]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Repo branch query should have succeeded");

    assert_eq!(locks.len(), 2);

    assert_eq!(locks[0].owner, foo_owner_id);
    assert_eq!(locks[1].owner, bar_owner_id);

    let foo_resource = &locks[0].resource;
    let bar_resource = &locks[1].resource;

    assert_eq!(foo_resource.branch, branch);
    assert_eq!(bar_resource.branch, branch);

    assert_eq!(foo_resource.hash, foo_hash);
    assert_eq!(bar_resource.hash, bar_hash);

    assert_eq!(foo_resource.description, foo_description);
    assert_eq!(bar_resource.description, bar_description);
}

#[tokio::test]
async fn test_repo_branch_desc_query() {
    let repository = RepositoryId::default();
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repo_branch: Vec<u8> = repository
        .data()
        .iter()
        .chain(branch.data().iter())
        .copied()
        .collect();

    let lock_entry = LockEntry {
        description: description.clone(),
        branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: Bytes::from_owner(repo_branch),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    let query = LockQuery::RepositoryBranchDescription(repository, branch, description.clone());

    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .with(eq(Arc::<str>::from(TABLE_NAME)), eq(query.clone()))
        .return_once(move |_, _| {
            Ok(QueryOutput {
                items: Some(vec![to_item(lock_entry).unwrap()]),
                ..QueryOutput::default()
            }
            .into())
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let locks = lock_store
        .query_locks(query)
        .await
        .expect("Repo branch description query should have succeeded");

    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].owner, owner_id);

    let resource = &locks[0].resource;

    assert_eq!(resource.branch, branch);
    assert_eq!(resource.hash, hash);
    assert_eq!(resource.description, description);
}

#[tokio::test]
async fn test_query_failure() {
    let mut dynamodb_mock = MockDynamoDb::default();

    dynamodb_mock
        .expect_query_paginated()
        .return_once(move |_, _: LockQuery| {
            Err(service_failure(DynamoErrorCode::ResourceNotFoundException))
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let hash: Hash = rand::random();
    let query = LockQuery::Hash(hash);

    let err = lock_store
        .query_locks(query)
        .await
        .expect_err("Query should have thrown a service error");

    assert!(matches!(err, LockError::Internal(_)));
}

#[tokio::test]
async fn unlock_fails_for_other_owner() {
    let mut dynamodb_mock = MockDynamoDb::default();

    let repository = RepositoryId::default();
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();
    let owner_id = "test123".to_string();
    let repo_branch: Vec<u8> = repository
        .data()
        .iter()
        .chain(branch.data().iter())
        .copied()
        .collect();

    let lock_entry = LockEntry {
        description: description.clone(),
        branch,
        hash,
        owner_id: owner_id.clone(),
        repository,
        repository_branch: Bytes::from_owner(repo_branch),
        timestamp: timestamp::rfc3339(UtcDateTime::now()),
    };

    dynamodb_mock.expect_transact_write_items().return_once(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(transaction_canceled(vec![CancellationReason {
                code: Some(ByteStr::from_static("ConditionalCheckFailed")),
                message: None,
                item: Some(Box::new(to_item(lock_entry).unwrap())),
            }]))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .unlock_resources(
            "some-owner",
            true,
            repository,
            &[LockResource {
                branch,
                hash,
                description,
            }],
        )
        .await
        .expect_err("Unlock should have returned an Error");

    assert!(matches!(err, LockError::LockNotOwned(_)));
}

#[tokio::test]
async fn unlock_returns_storage_error_for_unhandled_service_error() {
    let mut dynamodb_mock = MockDynamoDb::default();

    let repository = RepositoryId::default();
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();

    dynamodb_mock.expect_transact_write_items().return_once(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(service_failure(DynamoErrorCode::ResourceNotFoundException))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .unlock_resources(
            "some-owner",
            true,
            repository,
            &[LockResource {
                branch,
                hash,
                description,
            }],
        )
        .await
        .expect_err("Unlock should have returned an Error");

    assert!(matches!(err, LockError::Internal(_)));
}

/// Paused time: the ladder is the production one, and spending it for real would put a minute
/// of sleeping in the unit suite.
#[tokio::test(start_paused = true)]
async fn unlock_returns_slow_down_for_batch_statement_error_code() {
    let mut dynamodb_mock = MockDynamoDb::default();

    let repository = RepositoryId::default();
    let branch: BranchId = rand::random();
    let description = "/my/test/file.txt".to_string();
    let hash: Hash = rand::random();

    // `returning` rather than `return_once`: a throttle is waited out at this tier, so the service
    // is asked again until the ladder is spent.
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(transaction_canceled(vec![reason("ThrottlingError")]))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .unlock_resources(
            "some-owner",
            true,
            repository,
            &[LockResource {
                branch,
                hash,
                description,
            }],
        )
        .await
        .expect_err("Unlock should have returned an Error");

    assert!(matches!(err, LockError::SlowDown(_)));
}

/// A resource this test locks or unlocks; the values never matter, only that there is one.
fn one_resource() -> LockResource {
    LockResource {
        branch: rand::random(),
        hash: rand::random(),
        description: "/my/test/file.txt".to_string(),
    }
}

/// The whole transaction declined for throughput, which is not spelled `ThrottlingException`, is a
/// back-off like every other shedding shape.
#[tokio::test(start_paused = true)]
async fn a_shed_lock_acquisition_backs_off() {
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(service_failure(
                DynamoErrorCode::ProvisionedThroughputExceededException,
            ))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .lock_resources("some-owner", RepositoryId::default(), &[one_resource()])
        .await
        .expect_err("a shedding table must fail the acquisition");

    assert!(
        matches!(err, LockError::SlowDown(_)),
        "a shed acquisition must be retryable, got {err:?}"
    );
}

/// A cancellation that names nothing is not sent again.
///
/// The loop goes round only because a round shrank the set of items to write. A
/// `TransactionCanceledException` carrying no reasons — which is what the service answers some
/// cancellations with, and what an intermediary that reshapes the body leaves behind — shrinks
/// nothing, so sending it again is a hot loop, with no wait, against a service that has already
/// refused the request. A reason coded `None` says as little and reads the same way.
///
/// Congestion does not arrive here: every shedding shape leaves the loop as a `SlowDown` for the
/// ladder above, which waits between its attempts. This is the terminal case only, so it is
/// reported rather than retried.
#[tokio::test(start_paused = true)]
async fn a_cancellation_naming_nothing_is_not_sent_again() {
    for reasons_are_empty in [true, false] {
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = sent.clone();

        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock.expect_transact_write_items().returning(
            move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
                let attempt = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(attempt < 4, "the identical transaction was sent again");

                Err(transaction_canceled(if reasons_are_empty {
                    vec![]
                } else {
                    vec![reason("None")]
                }))
            },
        );

        let lock_store = DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        };

        let err = lock_store
            .lock_resources("some-owner", RepositoryId::default(), &[one_resource()])
            .await
            .expect_err("a cancellation that cannot be acted on is not an acquisition");

        assert!(
            matches!(err, LockError::Internal(_)),
            "sending it again cannot help, so this is terminal rather than a back-off: {err:?}"
        );
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

/// A cancelled release that names nothing is not a missing lock.
///
/// The reason that establishes not-found is a conditional check that failed with no row behind it.
/// A cancellation carrying no reasons — or only reasons coded `None` — establishes nothing, and
/// answering it with `LockNotFound` would tell a caller its lock had gone when the truth is that
/// its request could not be applied.
#[tokio::test(start_paused = true)]
async fn a_cancelled_release_naming_nothing_is_not_reported_as_missing() {
    for reasons_are_empty in [true, false] {
        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock.expect_transact_write_items().returning(
            move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
                Err(transaction_canceled(if reasons_are_empty {
                    vec![]
                } else {
                    vec![reason("None")]
                }))
            },
        );

        let lock_store = DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        };

        let err = lock_store
            .unlock_resources(
                "some-owner",
                /* validate_user */ true,
                RepositoryId::default(),
                &[one_resource()],
            )
            .await
            .expect_err("a cancelled release is not a release");

        assert!(
            matches!(err, LockError::Internal(_)),
            "nothing said the lock was missing, so it must not be reported as missing: {err:?}"
        );
    }
}

/// Another transaction held the item. Nothing about this request is wrong, so it waits its turn.
#[tokio::test(start_paused = true)]
async fn a_lock_entry_lost_to_a_transaction_conflict_backs_off() {
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(transaction_canceled(vec![reason("TransactionConflict")]))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .lock_resources("some-owner", RepositoryId::default(), &[one_resource()])
        .await
        .expect_err("a conflicted entry must fail the acquisition");

    assert!(
        matches!(err, LockError::SlowDown(_)),
        "a transaction conflict must be retryable, got {err:?}"
    );
}

/// A release the service sheds as a whole is a back-off.
#[tokio::test(start_paused = true)]
async fn a_shed_lock_release_backs_off() {
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(service_failure(DynamoErrorCode::RequestLimitExceeded))
        },
    );

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .unlock_resources(
            "some-owner",
            true,
            RepositoryId::default(),
            &[one_resource()],
        )
        .await
        .expect_err("a shedding table must fail the release");

    assert!(
        matches!(err, LockError::SlowDown(_)),
        "a shed release must be retryable, got {err:?}"
    );
}

/// Each failure of a table that couldn't be reached, didn't answer in time or failed on its side:
/// a 5xx answer, a failed connection and a spent budget.
const UNAVAILABLE_FAILURES: [fn() -> DynamoError; 3] = [
    || {
        AwsError::Aws(AwsCallError::service(ServiceError {
            resent: false,
            status: http::StatusCode::INTERNAL_SERVER_ERROR,
            code: DynamoErrorCode::InternalServerError,
            message: None,
            request_id: None,
            payload: ErrorPayload::None,
        }))
    },
    || {
        AwsError::Aws(AwsCallError::Transport(TransportError::Io(
            "connection refused".to_string(),
        )))
    },
    || AwsError::Aws(AwsCallError::Timeout),
];

/// A table that can't be reached, doesn't answer in time or fails on its side is unavailable once
/// the ladder runs out, for an acquisition and a query alike, and an entry a cancelled transaction
/// declines for a failure on the service's side is too; a refused request stays internal. Paused
/// time, so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn an_unreachable_table_is_unavailable() {
    for failure in UNAVAILABLE_FAILURES {
        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock
            .expect_transact_write_items()
            .returning(move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| Err(failure()));
        dynamodb_mock
            .expect_query_paginated::<LockQuery>()
            .returning(move |_, _| Err(failure()));
        let lock_store = DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        };

        let locked = lock_store
            .lock_resources("some-owner", RepositoryId::default(), &[one_resource()])
            .await
            .expect_err("an unavailable table fails the acquisition");
        let queried = lock_store
            .query_locks(LockQuery::Repository(RepositoryId::default()))
            .await
            .expect_err("an unavailable table fails the query");

        assert!(locked.is_unavailable(), "{locked:?}");
        assert!(queried.is_unavailable(), "{queried:?}");
    }

    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
            Err(transaction_canceled(vec![reason("InternalServerError")]))
        },
    );
    dynamodb_mock
        .expect_query_paginated::<LockQuery>()
        .returning(|_, _| Err(service_failure(DynamoErrorCode::ValidationException)));
    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };
    let declined = lock_store
        .unlock_resources(
            "some-owner",
            true,
            RepositoryId::default(),
            &[one_resource()],
        )
        .await
        .expect_err("a declined entry fails the release");
    let refused = lock_store
        .query_locks(LockQuery::Repository(RepositoryId::default()))
        .await
        .expect_err("a refused request fails the query");
    assert!(declined.is_unavailable(), "{declined:?}");
    assert!(refused.is_internal(), "{refused:?}");
}

/// A shed query is a back-off, which the ladder reconsiders, rather than an internal failure.
#[tokio::test(start_paused = true)]
async fn a_shed_lock_query_backs_off() {
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock
        .expect_query_paginated::<LockQuery>()
        .returning(|_, _| {
            Err(service_failure(
                DynamoErrorCode::ProvisionedThroughputExceededException,
            ))
        });

    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let err = lock_store
        .query_locks(LockQuery::Repository(RepositoryId::default()))
        .await
        .expect_err("a shedding table must fail the query");

    assert!(
        matches!(err, LockError::SlowDown(_)),
        "a shed query must be retryable, got {err:?}"
    );
}

/// A shed batch read of lock rows is a back-off.
#[tokio::test(start_paused = true)]
async fn a_shed_lock_status_check_backs_off() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let mut dynamodb_mock = MockDynamoDb::default();
            dynamodb_mock
                .expect_batch_get_item()
                .returning(|_, _, _, _| {
                    Err(service_failure(
                        DynamoErrorCode::ProvisionedThroughputExceededException,
                    ))
                });

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            let err = lock_store
                .check_locks_status(RepositoryId::default(), &[one_resource()])
                .await
                .expect_err("a shedding table must fail the status check");

            assert!(
                matches!(err, LockError::SlowDown(_)),
                "a shed status check must be retryable, got {err:?}"
            );
        })
        .await;
}

/// A status check whose batch read kept leaving keys unprocessed is a back-off, so the ladder asks
/// again, and the read that follows is the answer.
#[tokio::test(start_paused = true)]
async fn a_lock_status_check_left_unprocessed_is_retried_until_it_succeeds() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let reads = Arc::new(AtomicUsize::new(0));
            let mut dynamodb_mock = MockDynamoDb::default();
            let counted = reads.clone();
            dynamodb_mock
                .expect_batch_get_item()
                .returning(move |_, keys, _, _| {
                    if counted.fetch_add(1, Ordering::Relaxed) == 0 {
                        Err(AwsError::UnprocessedKeys {
                            remaining: keys.len(),
                        })
                    } else {
                        Ok(Vec::new())
                    }
                });

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            let locks = lock_store
                .check_locks_status(RepositoryId::default(), &[one_resource()])
                .await
                .expect("the read after the back-off answers");

            assert!(locks.is_empty());
            assert_eq!(reads.load(Ordering::Relaxed), 2);
        })
        .await;
}

/// A shed acquisition is sent again, and the acquisition that follows is the answer.
#[tokio::test(start_paused = true)]
async fn a_shed_lock_acquisition_is_retried_until_it_succeeds() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let sent = Arc::new(AtomicUsize::new(0));
            let counted = sent.clone();

            let mut dynamodb_mock = MockDynamoDb::default();
            dynamodb_mock.expect_transact_write_items().returning(
                move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
                    if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(service_failure(
                            DynamoErrorCode::ProvisionedThroughputExceededException,
                        ));
                    }

                    Ok(vec![WriteOutput::default()])
                },
            );

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            let resource = one_resource();
            let locks = lock_store
                .lock_resources(
                    "some-owner",
                    RepositoryId::default(),
                    std::slice::from_ref(&resource),
                )
                .await
                .expect("the acquisition after the shed one lands");

            assert_eq!(locks.len(), 1);
            assert_eq!(locks[0].resource.hash, resource.hash);
            assert_eq!(sent.load(Ordering::SeqCst), 2);
        })
        .await;
}

/// An unlock whose answer was lost is sent again under the same request token, so the service
/// answers it with the release it already applied rather than with the locks gone.
#[tokio::test(start_paused = true)]
async fn an_unlock_sent_again_reuses_its_request_token() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = tokens.clone();

            let mut dynamodb_mock = MockDynamoDb::default();
            dynamodb_mock.expect_transact_write_items().returning(
                move |_: &Arc<str>, _: Vec<TransactWriteItem>, token: Uuid| {
                    let mut recorded = recorded.lock().unwrap();
                    recorded.push(token);
                    if recorded.len() == 1 {
                        return Err(AwsError::Aws(AwsCallError::Timeout));
                    }

                    Ok(vec![WriteOutput::default()])
                },
            );

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            lock_store
                .unlock_resources(
                    "some-owner",
                    true,
                    RepositoryId::default(),
                    &[one_resource()],
                )
                .await
                .expect("the unlock sent again is answered");

            let tokens = tokens.lock().unwrap();
            assert_eq!(tokens.len(), 2);
            assert_eq!(tokens[0], tokens[1]);
        })
        .await;
}

/// The hashes of the lock rows `items` delete, in the order of the transaction.
fn deleted(items: &[TransactWriteItem]) -> Vec<Hash> {
    items
        .iter()
        .map(|item| {
            let TransactWriteItem::Delete(delete) = item else {
                panic!("an unlock only deletes, got {item:?}");
            };
            let hash = delete
                .key
                .get(HASH_KEY)
                .and_then(AttributeValue::as_blob)
                .expect("the row's hash key");
            Hash::from(hash)
        })
        .collect()
}

/// The rows a transaction deletes, and its request token.
type SentUnlock = (Vec<Hash>, Uuid);

/// A lock table that applies an unlock as `DynamoDB` applies a transaction of conditional deletes:
/// whole, or cancelled with one reason per item.
#[derive(Clone, Default)]
struct UnlockTable {
    /// The owner of each lock held, by the hash of its row.
    held: Arc<std::sync::Mutex<std::collections::HashMap<Hash, String>>>,
    /// Each transaction the table was sent.
    sent: Arc<std::sync::Mutex<Vec<SentUnlock>>>,
}

impl UnlockTable {
    /// A table where `owner` holds the locks on `resources`.
    fn holding(owner: &str, resources: &[LockResource]) -> Self {
        let table = Self::default();
        table.hold(owner, resources);
        table
    }

    fn hold(&self, owner: &str, resources: &[LockResource]) {
        self.held.lock().unwrap().extend(
            resources
                .iter()
                .map(|resource| (resource.hash, owner.to_string())),
        );
    }

    /// The hashes of the rows the table holds, sorted.
    fn left(&self) -> Vec<Hash> {
        let mut left: Vec<Hash> = self.held.lock().unwrap().keys().copied().collect();
        left.sort();
        left
    }

    /// The transactions sent so far.
    fn sent(&self) -> Vec<SentUnlock> {
        self.sent.lock().unwrap().clone()
    }

    fn apply(
        &self,
        items: &[TransactWriteItem],
        token: Uuid,
    ) -> Result<Vec<WriteOutput>, DynamoError> {
        let rows = deleted(items);
        self.sent.lock().unwrap().push((rows.clone(), token));
        let mut held = self.held.lock().unwrap();
        let reasons: Vec<CancellationReason> = items
            .iter()
            .zip(&rows)
            .map(|(item, row)| {
                let TransactWriteItem::Delete(delete) = item else {
                    panic!("an unlock only deletes, got {item:?}");
                };
                let caller = delete.values.iter().find_map(|(_, value)| value.as_str());
                match held.get(row) {
                    Some(owner) if caller.is_some_and(|caller| caller != owner) => {
                        reason_with_lock(
                            "ConditionalCheckFailed",
                            owner,
                            RepositoryId::default(),
                            BranchId::default(),
                            *row,
                            "held by another user",
                        )
                    }
                    None if delete.condition_expression.is_some() => {
                        reason("ConditionalCheckFailed")
                    }
                    _ => reason("None"),
                }
            })
            .collect();
        if reasons.iter().any(|reason| reason.code() != Some("None")) {
            return Err(transaction_canceled(reasons));
        }
        for row in &rows {
            held.remove(row);
        }
        Ok(vec![WriteOutput::default()])
    }

    /// A lock store over this table.
    fn store(&self) -> DynamoDbLockStore {
        let table = self.clone();
        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock.expect_transact_write_items().returning(
            move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| {
                table.apply(&items, token)
            },
        );
        DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        }
    }
}

fn hashes(resources: &[LockResource]) -> Vec<Hash> {
    resources.iter().map(|resource| resource.hash).collect()
}

/// An unlock whose every resource is locked is one transaction, whoever's locks the caller may
/// release.
#[tokio::test]
async fn an_unlock_of_held_locks_is_one_transaction() {
    for validate_user in [true, false] {
        let named = [one_resource(), one_resource(), one_resource()];
        let table = UnlockTable::holding("some-owner", &named);

        let released = table
            .store()
            .unlock_resources("some-owner", validate_user, RepositoryId::default(), &named)
            .await
            .expect("every lock is held");

        assert_eq!(released, named);
        assert_eq!(table.sent().len(), 1);
        assert_eq!(table.left(), []);
    }
}

/// An unlock of three resources of which one has no lock, whichever it is, sends the other two
/// again in one more transaction, under a token of its own, and answers those two in the order
/// named.
#[tokio::test]
async fn an_unlock_releases_the_locks_held_beside_a_resource_without_one() {
    for validate_user in [true, false] {
        for missing in 0..3 {
            let named = [one_resource(), one_resource(), one_resource()];
            let mut locked = named.to_vec();
            locked.remove(missing);
            let table = UnlockTable::holding("some-owner", &locked);

            let released = table
                .store()
                .unlock_resources("some-owner", validate_user, RepositoryId::default(), &named)
                .await
                .expect("the unlock releases what is held");

            assert_eq!(released, locked, "missing {missing}");
            assert_eq!(table.left(), [], "missing {missing}");
            let sent = table.sent();
            assert_eq!(sent.len(), 2, "missing {missing}");
            assert_eq!(sent[1].0, hashes(&locked), "missing {missing}");
            assert_ne!(
                sent[0].1, sent[1].1,
                "another set of items is another request"
            );
        }
    }
}

/// An unlock none of whose resources has a lock, one named alone or several, is one transaction and
/// fails as not found.
#[tokio::test]
async fn an_unlock_of_resources_without_a_lock_is_not_found() {
    for validate_user in [true, false] {
        for named in [vec![one_resource()], vec![one_resource(), one_resource()]] {
            let table = UnlockTable::default();

            let error = table
                .store()
                .unlock_resources("some-owner", validate_user, RepositoryId::default(), &named)
                .await
                .expect_err("no lock is there to release");

            assert!(matches!(error, LockError::LockNotFound(_)), "{error:?}");
            assert_eq!(table.sent().len(), 1);
        }
    }
}

/// An unlock that names a lock another user holds, wherever it stands beside a lock of the
/// caller's and a resource without one, is one transaction, fails as not owned and releases
/// nothing.
#[tokio::test]
async fn an_unlock_naming_a_lock_of_another_user_releases_nothing() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let named = [one_resource(), one_resource(), one_resource()];
        let table = UnlockTable::holding("some-owner", &named[..1]);
        table.hold("another-owner", &named[1..2]);
        let before = table.left();

        let error = table
            .store()
            .unlock_resources(
                "some-owner",
                true,
                RepositoryId::default(),
                &order.map(|index: usize| named[index].clone()),
            )
            .await
            .expect_err("a lock another user holds fails the unlock");

        assert!(
            matches!(error, LockError::LockNotOwned(_)),
            "order {order:?}: {error:?}"
        );
        assert_eq!(table.sent().len(), 1, "order {order:?}");
        assert_eq!(table.left(), before, "order {order:?}");
    }
}

/// A lock someone else releases between an unlock's two transactions is left out of a third, and
/// the answer names only the lock that one released.
#[tokio::test]
async fn an_unlock_leaves_out_a_lock_released_between_its_transactions() {
    let named = [one_resource(), one_resource(), one_resource()];
    let table = UnlockTable::holding("some-owner", &named[1..]);
    let released_meanwhile = named[1].hash;
    let applied = table.clone();
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| {
            let outcome = applied.apply(&items, token);
            applied.held.lock().unwrap().remove(&released_meanwhile);
            outcome
        },
    );
    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let released = lock_store
        .unlock_resources("some-owner", true, RepositoryId::default(), &named)
        .await
        .expect("the unlock releases what is still held");

    assert_eq!(released, named[2..]);
    assert_eq!(table.sent().len(), 3);
    assert_eq!(table.left(), []);
}

/// A lock another user takes between an unlock's two transactions fails the call as not owned, and
/// it releases nothing, where the second transaction names the resource. Where the first found the
/// resource without a lock, the call releases the others and answers them alone, and the other
/// user's lock stays held.
#[tokio::test]
async fn an_unlock_meets_a_lock_another_user_takes_between_its_transactions() {
    for (taken, fails) in [(2, true), (0, false)] {
        let named = [one_resource(), one_resource(), one_resource()];
        let table = UnlockTable::holding("some-owner", &named[1..]);
        let taken = named[taken].clone();
        let applied = table.clone();
        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock.expect_transact_write_items().returning(
            move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| {
                let outcome = applied.apply(&items, token);
                if applied.sent().len() == 1 {
                    applied.hold("another-owner", std::slice::from_ref(&taken));
                }
                outcome
            },
        );
        let lock_store = DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        };
        let before = table.left();

        let outcome = lock_store
            .unlock_resources("some-owner", true, RepositoryId::default(), &named)
            .await;

        assert_eq!(table.sent().len(), 2);
        if fails {
            let error = outcome.expect_err("a lock another user holds fails the unlock");
            assert!(matches!(error, LockError::LockNotOwned(_)), "{error:?}");
            assert_eq!(table.left(), before);
        } else {
            let released = outcome.expect("the resource was found without a lock");
            assert_eq!(released, named[1..]);
            assert_eq!(
                *table.held.lock().unwrap(),
                std::collections::HashMap::from([(named[0].hash, "another-owner".to_string())])
            );
        }
    }
}

/// The transaction an unlock sends for the locks that are held, whose answer is lost, is sent again
/// under its own token, so the service answers it with the release it already applied.
#[tokio::test(start_paused = true)]
async fn an_unlock_that_leaves_out_a_resource_reuses_its_second_token() {
    let named = [one_resource(), one_resource()];
    let table = UnlockTable::holding("some-owner", &named[1..]);
    let applied = table.clone();
    let mut dynamodb_mock = MockDynamoDb::default();
    dynamodb_mock.expect_transact_write_items().returning(
        move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| {
            let replayed = applied.sent().iter().any(|(_, sent)| *sent == token);
            if replayed {
                applied.sent.lock().unwrap().push((deleted(&items), token));
                return Ok(vec![WriteOutput::default()]);
            }
            applied.apply(&items, token)?;
            Err(AwsError::Aws(AwsCallError::Timeout))
        },
    );
    let lock_store = DynamoDbLockStore {
        dynamodb: dynamodb_mock.into(),
        table_name: Arc::from(TABLE_NAME),
    };

    let released = lock_store
        .unlock_resources("some-owner", true, RepositoryId::default(), &named)
        .await
        .expect("the transaction sent again is answered");

    assert_eq!(released, named[1..]);
    let sent = table.sent();
    assert_eq!(sent.len(), 3);
    assert_ne!(sent[0].1, sent[1].1);
    assert_eq!(sent[1].1, sent[2].1);
}

/// An unlock whose transaction applied without an answer, and whose every later attempt the table
/// shed, fails as unavailable, whether this store or the client below it sent the first of them: a
/// caller that takes a shed call for one that did nothing would find no lock next and take it that
/// there was none. Paused time, so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn an_unlock_that_went_unanswered_and_was_then_shed_is_unavailable() {
    fn shed(resent: bool) -> DynamoError {
        AwsError::Aws(AwsCallError::service(ServiceError {
            resent,
            status: http::StatusCode::BAD_REQUEST,
            code: DynamoErrorCode::RequestLimitExceeded,
            message: None,
            request_id: None,
            payload: ErrorPayload::None,
        }))
    }
    let first_failures: [fn() -> DynamoError; 2] =
        [|| AwsError::Aws(AwsCallError::Timeout), || shed(true)];
    for first_failure in first_failures {
        let named = [one_resource()];
        let table = UnlockTable::holding("some-owner", &named);
        let applied = table.clone();
        let mut dynamodb_mock = MockDynamoDb::default();
        dynamodb_mock.expect_transact_write_items().returning(
            move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| {
                if !applied.sent().is_empty() {
                    return Err(shed(false));
                }
                applied.apply(&items, token)?;
                Err(first_failure())
            },
        );
        let lock_store = DynamoDbLockStore {
            dynamodb: dynamodb_mock.into(),
            table_name: Arc::from(TABLE_NAME),
        };

        let error = lock_store
            .unlock_resources("some-owner", true, RepositoryId::default(), &named)
            .await
            .expect_err("no attempt was answered with a release");

        assert!(error.is_unavailable(), "{error:?}");
        assert_eq!(table.left(), []);
    }
}

/// An unlock of more resources than one transaction takes sends them in several, and a resource
/// without a lock is left out of its own transaction alone.
#[tokio::test]
async fn an_unlock_past_one_transaction_leaves_out_the_resource_without_a_lock() {
    let limit = UnlockTable::default()
        .store()
        .max_lock_batch()
        .expect("the store names its limit");
    let named: Vec<LockResource> = (0..=limit + 1).map(|_| one_resource()).collect();
    let missing = limit;
    let mut locked = named.clone();
    locked.remove(missing);
    let table = UnlockTable::holding("some-owner", &locked);

    let released = table
        .store()
        .unlock_resources("some-owner", true, RepositoryId::default(), &named)
        .await
        .expect("the unlock releases what is held");

    assert_eq!(released, locked);
    assert_eq!(table.left(), []);
    let sizes: Vec<usize> = table.sent().iter().map(|(rows, _)| rows.len()).collect();
    assert_eq!(sizes, [limit, 2, 1]);
}

/// A lock the caller already holds is dropped from the request and the rest sent again; the answer
/// names only the locks the retry took.
#[tokio::test]
async fn an_acquisition_drops_locks_the_caller_holds_and_retries_the_rest() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let owner_id = "some-owner";
            let repository = RepositoryId::default();
            let held = one_resource();
            let wanted = one_resource();

            let sent = Arc::new(AtomicUsize::new(0));
            let counted = sent.clone();
            let held_row = held.clone();
            let first_token = std::sync::Mutex::new(None);

            let mut dynamodb_mock = MockDynamoDb::default();
            dynamodb_mock.expect_transact_write_items().returning(
                move |_: &Arc<str>, items: Vec<TransactWriteItem>, token: Uuid| match counted
                    .fetch_add(1, Ordering::SeqCst)
                {
                    0 => {
                        assert_eq!(items.len(), 2);
                        *first_token.lock().unwrap() = Some(token);
                        Err(transaction_canceled(vec![
                            reason_with_lock(
                                "ConditionalCheckFailed",
                                owner_id,
                                repository,
                                held_row.branch,
                                held_row.hash,
                                &held_row.description,
                            ),
                            reason("None"),
                        ]))
                    }
                    1 => {
                        assert_eq!(items.len(), 1, "the held lock is not requested again");
                        assert_ne!(
                            Some(token),
                            *first_token.lock().unwrap(),
                            "a shrunk request is a transaction of its own"
                        );
                        Ok(vec![WriteOutput::default()])
                    }
                    _ => panic!("the shrunk request succeeded, so nothing is sent after it"),
                },
            );

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            let locks = lock_store
                .lock_resources(owner_id, repository, &[held.clone(), wanted.clone()])
                .await
                .expect("a held lock is not a conflict");

            assert_eq!(locks.len(), 1);
            assert_eq!(locks[0].resource.hash, wanted.hash);
            assert_eq!(sent.load(Ordering::SeqCst), 2);
        })
        .await;
}

/// A cancellation naming a lock of the caller's that the request did not ask for shrinks nothing,
/// so it is internal and the request is not sent again.
#[tokio::test]
async fn an_acquisition_cancelled_over_a_lock_it_did_not_request_is_internal() {
    LORE_CONTEXT
        .scope(crate::store::setup_execution("test".to_string()), async {
            let owner_id = "some-owner";
            let repository = RepositoryId::default();
            let elsewhere = one_resource();

            let mut dynamodb_mock = MockDynamoDb::default();
            dynamodb_mock
                .expect_transact_write_items()
                .times(1)
                .return_once(move |_: &Arc<str>, _: Vec<TransactWriteItem>, _: Uuid| {
                    Err(transaction_canceled(vec![reason_with_lock(
                        "ConditionalCheckFailed",
                        owner_id,
                        repository,
                        elsewhere.branch,
                        elsewhere.hash,
                        &elsewhere.description,
                    )]))
                });

            let lock_store = DynamoDbLockStore {
                dynamodb: dynamodb_mock.into(),
                table_name: Arc::from(TABLE_NAME),
            };

            let err = lock_store
                .lock_resources(owner_id, repository, &[one_resource()])
                .await
                .expect_err("a cancellation naming no requested lock is not an acquisition");

            assert!(
                matches!(err, LockError::Internal(_)),
                "expected an internal failure, got {err:?}"
            );
        })
        .await;
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Foo {
    address: Address,
    context: Context,
    hash: lore_storage::Hash,
}

impl Default for Foo {
    fn default() -> Self {
        Foo {
            address: Address {
                hash: lore_storage::Hash::from([5; 32]),
                context: Context::from([6; 16]),
            },
            hash: lore_storage::Hash::from([7; 32]),
            context: Context::from([8; 16]),
        }
    }
}

/// An `Address` encodes as hyphenated hex text while a `Hash` and a `Context` encode as binary,
/// and rows in production hold both spellings. `lore-base` chooses between them by inspecting the
/// serializer's type name, so a change of serializer that got this wrong would rewrite every
/// table's key type in silence — which is what this asserts against.
#[test]
fn test_dynamo_serde_with_addresses() {
    const ADDRESS: &str = "0505050505050505050505050505050505050505050505050505050505050505-\
                           06060606060606060606060606060606";

    let mut binary = Item::new();
    binary.insert(
        ByteStr::from_static("address"),
        AttributeValue::string(ADDRESS),
    );
    binary.insert(
        ByteStr::from_static("hash"),
        AttributeValue::blob([7u8; 32]),
    );
    binary.insert(
        ByteStr::from_static("context"),
        AttributeValue::blob([8u8; 16]),
    );

    let default_item = Foo::default();
    let encoded: Item = to_item(&default_item).unwrap();
    assert_eq!(encoded, binary);

    let decoded: Foo = from_item(binary).unwrap();
    assert_eq!(default_item, decoded);

    // The same row with hash and context written as hex text, which is how older rows hold them.
    let mut textual = Item::new();
    textual.insert(
        ByteStr::from_static("address"),
        AttributeValue::string(ADDRESS),
    );
    textual.insert(
        ByteStr::from_static("hash"),
        AttributeValue::string("0707070707070707070707070707070707070707070707070707070707070707"),
    );
    textual.insert(
        ByteStr::from_static("context"),
        AttributeValue::string("08080808080808080808080808080808"),
    );

    let decoded: Foo = from_item(textual).unwrap();
    assert_eq!(default_item, decoded);
}

fn locked_at(timestamp: &str) -> Option<u64> {
    LockData::try_from(LockEntry {
        timestamp: timestamp.to_string(),
        ..LockEntry::default()
    })
    .ok()
    .map(|lock| lock.locked_at)
}

/// Lock records are shared by servers of every version, so a record's time is read with 0, 3, 6 or
/// 9 fractional digits.
#[test]
fn a_lock_record_time_is_read_as_any_version_writes_it() {
    for timestamp in [
        "2026-11-22T12:45:20.303+00:00",
        "2026-11-22T12:45:20.303350+00:00",
        "2026-11-22T12:45:20.303350755+00:00",
    ] {
        assert_eq!(locked_at(timestamp), Some(1_795_351_520_303), "{timestamp}");
    }
    assert_eq!(
        locked_at("2026-11-22T12:45:20+00:00"),
        Some(1_795_351_520_000)
    );
}

#[test]
fn a_lock_record_time_that_is_not_rfc3339_is_refused() {
    assert_eq!(locked_at("Sun, 22 Nov 2026 12:45:20 +0000"), None);
    assert_eq!(locked_at(""), None);
}

#[tokio::test]
async fn whether_a_repository_may_hold_a_lock_is_answered_without_a_read() {
    let lock_store = DynamoDbLockStore {
        dynamodb: MockDynamoDb::default().into(),
        table_name: Arc::from(TABLE_NAME),
    };
    assert!(
        lock_store
            .holds_any(rand::random())
            .await
            .expect("the store answers"),
        "a repository may hold a lock no consistent read can rule out"
    );
}
