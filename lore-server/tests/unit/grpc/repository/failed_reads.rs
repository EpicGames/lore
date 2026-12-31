// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a create and a listing of repositories, in either API, answer where the store doesn't
//! answer a read of another repository's metadata.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::test_util::ReadFault;
use rand::random;
use tonic::Code;
use tonic::Status;

use crate::log_capture::CapturedLogs;
use crate::store::test_support::FAILED_READS;
use crate::store::test_support::bound_id;
use crate::store::test_support::branch_absent;
use crate::store::test_support::damaged_records_logged;
use crate::store::test_support::failing_metadata_reads;
use crate::store::test_support::seed_metadata;
use crate::store::test_support::server_context;
use crate::store::test_support::test_store_create;
use crate::store::test_support::with_blob_fault;
use crate::util::test_support::FixedCatalog;

/// A create of repository `id` as [`Self::NAME`], over the stores it runs on.
pub(crate) struct Create {
    pub id: RepositoryId,
    pub default_branch: Context,
    pub immutable_store: Arc<dyn ImmutableStore>,
    pub mutable_store: Arc<dyn MutableStore>,
}

impl Create {
    pub const NAME: &str = "the-repository";
}

/// Checks that `create` answers the failure and writes nothing where the metadata of the
/// repository that holds the name fails to read, rather than take the name for a free one.
///
/// A caller pauses the clock, so that a throttled read's back-off passes at once.
pub(crate) async fn check_create_of_a_held_name<F>(create: impl Fn(Create) -> F)
where
    F: Future<Output = Result<(), Status>>,
{
    for (fault, code) in FAILED_READS {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("create stores");
        let id = random::<RepositoryId>();
        let holder = random::<RepositoryId>();
        let default_branch = Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async {
            let held = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                holder,
                Create::NAME,
            )
            .await;
            repository::store_name_to_id(held.clone(), Create::NAME, holder)
                .await
                .expect("the holder's name is mapped");
            let metadata = repository::metadata_hash(held)
                .await
                .expect("the holder has metadata");
            let faulty = with_blob_fault(&immutable_store, holder, metadata, fault).await;

            let answered = create(Create {
                id,
                default_branch,
                immutable_store: faulty,
                mutable_store: mutable_store.clone(),
            })
            .await;

            assert_eq!(
                answered.map_err(|status| status.code()),
                Err(code),
                "{fault:?}"
            );
            let created = repository::metadata_hash(server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
            ))
            .await;
            assert!(
                created
                    .as_ref()
                    .is_err_and(|err| err.is_address_not_found()),
                "{fault:?}: {created:?}"
            );
            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, Create::NAME).await,
                holder
            );
        }))
        .await;
    }
}

/// A listing of the repositories a catalog names, over the stores it runs on. It answers their
/// names.
pub(crate) struct List {
    pub catalog: Arc<FixedCatalog>,
    pub immutable_store: Arc<dyn ImmutableStore>,
    pub mutable_store: Arc<dyn MutableStore>,
}

/// What `list` answers for the repositories `first` and `second`, where the metadata of `second`
/// reads as `fault` says, or its metadata key fails to load for no fault: their names, sorted, or
/// the code of the failure.
async fn listed_with_fault<F>(
    fault: Option<ReadFault>,
    list: impl FnOnce(List) -> F,
) -> Result<Vec<String>, Code>
where
    F: Future<Output = Result<Vec<String>, Status>>,
{
    let (first, second) = (random::<RepositoryId>(), random::<RepositoryId>());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");
    Box::pin(LORE_CONTEXT.scope(execution, async {
        let seed =
            |id, name| seed_metadata(immutable_store.clone(), mutable_store.clone(), id, name);
        seed(first, "first").await;
        let metadata = repository::metadata_hash(seed(second, "second").await)
            .await
            .expect("the repository has metadata");
        let (immutable_store, mutable_store) = match fault {
            Some(fault) => (
                with_blob_fault(&immutable_store, second, metadata, fault).await,
                mutable_store.clone(),
            ),
            None => (
                immutable_store.clone(),
                failing_metadata_reads(mutable_store.clone(), second),
            ),
        };

        let mut names = list(List {
            catalog: Arc::new(FixedCatalog(vec![first, second])),
            immutable_store,
            mutable_store,
        })
        .await
        .map_err(|status| status.code())?;
        names.sort();
        Ok(names)
    }))
    .await
}

/// Checks that `list` fails where the store fails to read a repository's metadata, rather than
/// answer without the repository.
///
/// A caller pauses the clock, so that a throttled read's back-off passes at once.
pub(crate) async fn check_a_failed_read_fails_the_list<F>(list: impl Fn(List) -> F)
where
    F: Future<Output = Result<Vec<String>, Status>>,
{
    for (fault, code) in [
        (None, Code::Internal),
        (Some(ReadFault::Failed), Code::Internal),
        (Some(ReadFault::Throttled), Code::ResourceExhausted),
    ] {
        assert_eq!(
            listed_with_fault(fault, &list).await,
            Err(code),
            "{fault:?}"
        );
    }
}

/// Checks that `list` leaves out a repository whose metadata is damaged with a warning, and one
/// whose metadata the store doesn't hold without one, beside every other repository.
pub(crate) async fn check_only_an_unusable_record_is_left_out<F>(list: impl Fn(List) -> F)
where
    F: Future<Output = Result<Vec<String>, Status>>,
{
    for (fault, warnings) in [(ReadFault::Damaged, 1), (ReadFault::Absent, 0)] {
        let (logs, _guard) = CapturedLogs::start();
        assert_eq!(
            listed_with_fault(Some(fault), &list).await,
            Ok(vec!["first".to_string()]),
            "{fault:?}"
        );
        assert_eq!(damaged_records_logged(&logs), warnings, "{fault:?}");
    }
}
