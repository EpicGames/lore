// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The scope records of a repository: their lifecycle writes, reads and refusals, and the
//! default scope.

mod races;
mod remote;

use std::sync::Arc;
use std::sync::Mutex;

use lore_base::types::Hash;
use lore_revision::branch::record;
use lore_revision::branch::record::NamedRecord;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope;
use lore_revision::scope::Archived;
use lore_revision::scope::Refused;
use lore_revision::scope::Scope;
use lore_revision::scope::ScopeError;
use lore_revision::scope::ScopeId;
use lore_revision::scope::Scopes;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::test_util::StoreCall;

use crate::branch::hooked_repository;
use crate::race_fixture::null_repository;
use crate::race_fixture::scope_id;
use crate::race_fixture::scoped;
use crate::scope_races;

/// Creates scope `byte` named `name` in `repository`, by `creator` at 7. A create the scope's
/// state refuses panics.
async fn create(
    repository: &Arc<RepositoryContext>,
    byte: u8,
    name: &str,
) -> Result<Scope, ScopeError> {
    scope::create(repository.clone(), scope_id(byte), name, "creator", 7)
        .await
        .map(|created| created.expect("the create is not refused"))
}

/// The live scope `name` maps to in `repository`.
async fn by_name(repository: &Arc<RepositoryContext>, name: &str) -> Option<Scope> {
    scope::get_by_name(repository.clone(), name)
        .await
        .expect("reading a scope by name")
}

/// Scope `byte` of `repository`.
async fn by_id(repository: &Arc<RepositoryContext>, byte: u8) -> Option<Scope> {
    scope::get(repository.clone(), scope_id(byte))
        .await
        .expect("reading a scope by id")
}

/// The value the mapping of `name` holds in `repository`, zero for none.
async fn mapping_value(repository: &Arc<RepositoryContext>, name: &str) -> Hash {
    record::mapping_value::<Scopes>(repository.clone(), name)
        .await
        .expect("reading the mapping of a scope name")
}

/// Whether scope `byte` of `repository` is live.
async fn is_live(repository: &Arc<RepositoryContext>, byte: u8) -> bool {
    scope::is_live(repository.clone(), scope_id(byte))
        .await
        .expect("reading whether a scope is live")
}

/// The live scope `byte` named `name`, as a create by `creator` at 7 makes it.
fn live(byte: u8, name: &str) -> Scope {
    Scope {
        id: scope_id(byte),
        name: name.to_string(),
        creator: "creator".to_string(),
        created: 7,
        archived: false,
    }
}

/// [`live`] scope `byte`, archived.
fn archived(byte: u8) -> Scope {
    Scope {
        name: String::new(),
        archived: true,
        ..live(byte, "")
    }
}

#[tokio::test]
async fn a_created_scope_reads_by_id_and_by_name_regardless_of_case() {
    scoped(async {
        let repository = null_repository().await;
        assert_eq!(
            create(&repository, 1, "Release").await.unwrap(),
            live(1, "Release")
        );
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "Release")));
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "Release"))
        );
        assert_eq!(by_name(&repository, "other").await, None);
        assert_eq!(by_id(&repository, 2).await, None);
    })
    .await;
}

#[tokio::test]
async fn a_create_repeated_with_the_same_request_answers_the_scope() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        assert_eq!(
            create(&repository, 1, "release").await.unwrap(),
            live(1, "release")
        );
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
    })
    .await;
}

#[tokio::test]
async fn a_create_under_an_existing_id_with_another_request_is_refused() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        for name in ["other", "Release"] {
            let err = create(&repository, 1, name).await.unwrap_err();
            assert!(err.is_already_exists(), "{name}: {err:?}");
        }
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "release")));
    })
    .await;
}

/// A create of an archived scope's id is refused as archived under any name, its old one
/// included, and writes nothing.
#[tokio::test]
async fn a_create_of_an_archived_scope_is_refused_and_writes_nothing() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let metadata = record::metadata_key::<Scopes>(repository.clone(), scope_id(1))
            .await
            .unwrap();
        for name in ["release", "other"] {
            assert_eq!(
                scope::create(repository.clone(), scope_id(1), name, "creator", 7)
                    .await
                    .unwrap(),
                Err(Refused::Archived),
                "{name}"
            );
            assert!(
                record::name_mapping::<Scopes>(repository.clone(), name)
                    .await
                    .unwrap()
                    .is_zero(),
                "{name}"
            );
        }
        assert_eq!(
            record::metadata_key::<Scopes>(repository.clone(), scope_id(1))
                .await
                .unwrap(),
            metadata
        );
    })
    .await;
}

#[tokio::test]
async fn a_create_of_a_taken_name_is_refused_in_any_case() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        let err = create(&repository, 2, "RELEASE").await.unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        assert_eq!(by_id(&repository, 2).await, None);
    })
    .await;
}

#[tokio::test]
async fn names_follow_the_branch_name_rules_and_reserve_default() {
    scoped(async {
        let repository = null_repository().await;
        let id_like = scope_id(9).to_string();
        let too_long = "n".repeat(lore_revision::branch::MAX_NAME_LEN + 1);
        for name in ["", "default", "Default", "DEFAULT", &id_like, &too_long] {
            let err = create(&repository, 1, name).await.unwrap_err();
            assert!(err.is_invalid_arguments(), "{name:?}: {err:?}");
        }
        create(&repository, 1, "fine").await.unwrap();
        for name in ["", "default", "DeFault", &id_like] {
            let err = scope::rename(repository.clone(), scope_id(1), name)
                .await
                .unwrap_err();
            assert!(err.is_invalid_arguments(), "{name:?}: {err:?}");
        }
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let err = scope::restore(repository.clone(), scope_id(1), "default")
            .await
            .unwrap_err();
        assert!(err.is_invalid_arguments(), "{err:?}");
    })
    .await;
}

#[tokio::test]
async fn a_zero_id_or_the_default_scopes_id_is_not_created() {
    scoped(async {
        let repository = null_repository().await;
        for id in [ScopeId::default(), scope::default_scope_id(repository.id)] {
            let err = scope::create(repository.clone(), id, "release", "creator", 7)
                .await
                .unwrap_err();
            assert!(err.is_invalid_arguments(), "{id}: {err:?}");
        }
    })
    .await;
}

/// The default scope is answered by its id and by its name, in any case, from a store that fails
/// every call: it has no stored state.
#[tokio::test]
async fn the_default_scope_is_answered_without_a_store_read() {
    scoped(async {
        let repository =
            hooked_repository(|_, _, _| Err(StoreError::internal("the store is not read"))).await;
        let default = scope::default_scope(repository.id);
        assert_eq!(
            scope::get(repository.clone(), default.id).await.unwrap(),
            Some(default.clone())
        );
        assert!(
            scope::is_live(repository.clone(), default.id)
                .await
                .unwrap()
        );
        for name in ["default", "DEFAULT"] {
            assert_eq!(
                scope::get_by_name(repository.clone(), name).await.unwrap(),
                Some(default.clone()),
                "{name}"
            );
        }
        assert!(
            scope::get(repository.clone(), scope_id(1)).await.is_err(),
            "a stored scope is read from the store"
        );
    })
    .await;
}

#[tokio::test]
async fn repositories_have_default_scopes_of_their_own() {
    assert_ne!(
        scope::default_scope_id(RepositoryId::from([3; 16])),
        scope::default_scope_id(RepositoryId::from([4; 16]))
    );
}

#[tokio::test]
async fn the_default_scope_takes_no_lifecycle_write() {
    scoped(async {
        let repository = null_repository().await;
        let default = scope::default_scope_id(repository.id);
        assert_eq!(
            scope::rename(repository.clone(), default, "other")
                .await
                .unwrap(),
            Err(Refused::Default)
        );
        assert_eq!(
            scope::archive(repository.clone(), default).await.unwrap(),
            Err(Refused::Default)
        );
        assert_eq!(
            scope::restore(repository.clone(), default, "other")
                .await
                .unwrap(),
            Err(Refused::Default)
        );
        assert_eq!(by_name(&repository, "other").await, None);
    })
    .await;
}

#[tokio::test]
async fn a_rename_moves_the_name_and_frees_the_old_one() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        assert_eq!(
            scope::rename(repository.clone(), scope_id(1), "shipped")
                .await
                .unwrap(),
            Ok(live(1, "shipped"))
        );
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "shipped")));
        assert_eq!(
            by_name(&repository, "shipped").await,
            Some(live(1, "shipped"))
        );
        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            create(&repository, 2, "release").await.unwrap(),
            live(2, "release")
        );
    })
    .await;
}

/// A rename to the name the scope holds answers the scope, and one that changes only the name's
/// case swaps the name in the metadata alone: the name's mapping keeps the claim it held.
#[tokio::test]
async fn a_rename_to_the_same_name_or_its_case_keeps_the_mapping() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        let claim = mapping_value(&repository, "release").await;
        assert_eq!(
            scope::rename(repository.clone(), scope_id(1), "release")
                .await
                .unwrap(),
            Ok(live(1, "release"))
        );
        assert_eq!(mapping_value(&repository, "release").await, claim);
        assert_eq!(
            scope::rename(repository.clone(), scope_id(1), "Release")
                .await
                .unwrap(),
            Ok(live(1, "Release"))
        );
        assert_eq!(mapping_value(&repository, "Release").await, claim);
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "Release")));
        assert_eq!(
            by_name(&repository, "RELEASE").await,
            Some(live(1, "Release"))
        );
    })
    .await;
}

#[tokio::test]
async fn a_rename_to_a_taken_name_is_refused_and_changes_nothing() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        create(&repository, 2, "hotfix").await.unwrap();
        let err = scope::rename(repository.clone(), scope_id(1), "HOTFIX")
            .await
            .unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "release")));
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
        assert_eq!(
            by_name(&repository, "hotfix").await,
            Some(live(2, "hotfix"))
        );
    })
    .await;
}

/// An archive removes the name and keeps the record, and answers that it found the scope live;
/// a repeat answers that it found the scope archived.
#[tokio::test]
async fn an_archive_removes_the_name_and_keeps_the_record() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        assert_eq!(
            scope::archive(repository.clone(), scope_id(1))
                .await
                .unwrap(),
            Ok(Archived {
                scope: archived(1),
                was_live: true
            })
        );
        assert_eq!(by_id(&repository, 1).await, Some(archived(1)));
        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            scope::archive(repository.clone(), scope_id(1))
                .await
                .unwrap(),
            Ok(Archived {
                scope: archived(1),
                was_live: false
            })
        );
        assert_eq!(
            create(&repository, 2, "release").await.unwrap(),
            live(2, "release")
        );
    })
    .await;
}

/// A scope is live from its create until its archive, and a scope without metadata isn't.
#[tokio::test]
async fn a_scope_is_live_until_it_is_archived() {
    scoped(async {
        let repository = null_repository().await;
        assert!(!is_live(&repository, 1).await, "a scope without metadata");
        create(&repository, 1, "release").await.unwrap();
        assert!(is_live(&repository, 1).await, "a created scope");
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        assert!(!is_live(&repository, 1).await, "an archived scope");
    })
    .await;
}

#[tokio::test]
async fn an_archived_scope_is_restored_under_a_name_and_not_renamed() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            scope::rename(repository.clone(), scope_id(1), "other")
                .await
                .unwrap(),
            Err(Refused::Archived)
        );
        assert_eq!(by_name(&repository, "other").await, None);
        assert_eq!(
            scope::restore(repository.clone(), scope_id(1), "revived")
                .await
                .unwrap(),
            Ok(live(1, "revived"))
        );
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "revived")));
        assert_eq!(
            by_name(&repository, "revived").await,
            Some(live(1, "revived"))
        );
        assert_eq!(by_name(&repository, "release").await, None);
    })
    .await;
}

/// A restore repeated after it succeeded answers the scope, as a repeated create does, and one
/// under any other name, one that differs only in case included, fails as the scope exists.
#[tokio::test]
async fn a_repeated_restore_answers_the_scope() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        scope::restore(repository.clone(), scope_id(1), "revived")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            scope::restore(repository.clone(), scope_id(1), "revived")
                .await
                .unwrap(),
            Ok(live(1, "revived"))
        );
        let err = scope::restore(repository.clone(), scope_id(1), "Revived")
            .await
            .unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "revived")));
    })
    .await;
}

#[tokio::test]
async fn a_live_scope_is_not_restored_under_another_name() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        let err = scope::restore(repository.clone(), scope_id(1), "other")
            .await
            .unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        assert_eq!(by_name(&repository, "other").await, None);
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "release")));
    })
    .await;
}

#[tokio::test]
async fn a_restore_under_a_taken_name_is_refused_and_leaves_the_scope_archived() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        create(&repository, 2, "release").await.unwrap();
        let err = scope::restore(repository.clone(), scope_id(1), "Release")
            .await
            .unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        assert_eq!(by_id(&repository, 1).await, Some(archived(1)));
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(2, "release"))
        );
    })
    .await;
}

#[tokio::test]
async fn a_write_of_a_scope_without_metadata_is_not_found() {
    scoped(async {
        let repository = null_repository().await;
        let missing = scope_id(5);
        let rename = scope::rename(repository.clone(), missing, "other").await;
        let archive = scope::archive(repository.clone(), missing).await;
        let restore = scope::restore(repository.clone(), missing, "other").await;
        assert!(rename.is_err_and(|err| err.is_not_found()));
        assert!(archive.is_err_and(|err| err.is_not_found()));
        assert!(restore.is_err_and(|err| err.is_not_found()));
    })
    .await;
}

/// A rename that stopped before it released the scope's old name leaves the name mapped to the
/// scope: a lookup by it finds none, and it stays taken until the next write of the scope releases
/// it.
#[tokio::test]
async fn an_old_name_a_stopped_rename_left_is_released_by_the_next_write() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope_races::stop_at(
            &repository,
            scope_races::Op::Rename(scope_races::RACED, "shipped"),
            lore_revision::test_util::BranchStep::RenameReleasing,
        )
        .await;
        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            by_name(&repository, "shipped").await,
            Some(live(1, "shipped"))
        );
        let err = create(&repository, 2, "release").await.unwrap_err();
        assert!(err.is_already_exists(), "{err:?}");
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            create(&repository, 2, "release").await.unwrap(),
            live(2, "release")
        );
    })
    .await;
}

/// An archive that stopped before it released the scope's name leaves the name mapped to it: a
/// restore under another name releases it, and the name is free.
#[tokio::test]
async fn a_restore_releases_the_name_a_stopped_archive_left() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope_races::stop_at(
            &repository,
            scope_races::Op::Archive(scope_races::RACED),
            lore_revision::test_util::BranchStep::ArchiveReleasing,
        )
        .await;
        assert_eq!(by_id(&repository, 1).await, Some(archived(1)));
        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            scope::restore(repository.clone(), scope_id(1), "revived")
                .await
                .unwrap(),
            Ok(live(1, "revived"))
        );
        assert_eq!(
            create(&repository, 2, "release").await.unwrap(),
            live(2, "release")
        );
    })
    .await;
}

/// A release of an older claim of a name by a scope leaves a later claim of it by the scope.
#[tokio::test]
async fn a_stale_release_leaves_a_later_claim_of_the_name() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        for name in ["shipped", "release"] {
            scope::rename(repository.clone(), scope_id(1), name)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(
            !record::release_held::<Scopes>(repository.clone(), scope_id(1), "release", 1)
                .await
                .unwrap()
        );
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
    })
    .await;
}

/// A create that stopped after its metadata leaves a scope no name maps to, and a repeated create
/// of it claims the name.
#[tokio::test]
async fn a_repeated_create_claims_the_name_a_stopped_create_left_unclaimed() {
    scoped(async {
        let repository = null_repository().await;
        scope_races::stop_at(
            &repository,
            scope_races::Op::Create(scope_races::RACED, "release"),
            lore_revision::test_util::BranchStep::CreateMetadataStored,
        )
        .await;
        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            by_id(&repository, scope_races::RACED).await,
            Some(live(1, "release"))
        );
        assert_eq!(
            create(&repository, 1, "release").await.unwrap(),
            live(1, "release")
        );
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
    })
    .await;
}

/// A restore under the scope's own name that stopped after its claim, then an archive that settled
/// it and stopped before its release, leave the name marked released: the next archive releases it,
/// and the name is free.
#[tokio::test]
async fn an_archive_releases_the_name_a_settled_restore_under_it_claimed() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        scope_races::stop_at(
            &repository,
            scope_races::Op::Restore(scope_races::RACED, "release"),
            lore_revision::test_util::BranchStep::RestoreNameClaimed,
        )
        .await;
        scope_races::stop_at(
            &repository,
            scope_races::Op::Archive(scope_races::RACED),
            lore_revision::test_util::BranchStep::PendingRestoreSettled,
        )
        .await;
        assert_eq!(
            scope::archive(repository.clone(), scope_id(1))
                .await
                .unwrap()
                .map(|archived| archived.scope),
            Ok(archived(1))
        );
        assert_eq!(
            create(&repository, 2, "release").await.unwrap(),
            live(2, "release")
        );
    })
    .await;
}

/// A name whose mapping names a scope without metadata, as a create whose claim landed and whose
/// metadata its failed write then removed leaves it, is free: a lookup by it finds no scope, and a
/// create of another scope claims it.
#[tokio::test]
async fn a_name_mapped_to_a_scope_without_metadata_is_free() {
    scoped(async {
        let repository = null_repository().await;
        let stale = Scopes::mapping(scope_id(9), 1);
        record::swap_mapping::<Scopes>(repository.clone(), "release", Hash::default(), stale)
            .await
            .expect("mapping the name to a scope without metadata");

        assert_eq!(by_name(&repository, "release").await, None);
        assert_eq!(
            create(&repository, 1, "release").await.unwrap(),
            live(1, "release")
        );
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
    })
    .await;
}

/// The scope writes store a scope's metadata key and its name's mapping under the scope key types,
/// which only the scope requests write, and under no other.
#[tokio::test]
async fn the_scope_writes_store_under_the_scope_key_types() {
    scoped(async {
        let written = Arc::new(Mutex::new(Vec::new()));
        let recorded = written.clone();
        let repository = hooked_repository(move |call, _, key_type| {
            if matches!(call, StoreCall::Store | StoreCall::CompareAndSwap) {
                recorded
                    .lock()
                    .expect("the written key types")
                    .push(key_type);
            }
            Ok(())
        })
        .await;

        create(&repository, 1, "release").await.unwrap();
        scope::rename(repository.clone(), scope_id(1), "shipped")
            .await
            .unwrap()
            .unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();

        let mut written = written.lock().expect("the written key types").clone();
        written.sort_by_key(|key_type| *key_type as u8);
        written.dedup();
        assert_eq!(written, [KeyType::ScopeMetadata, KeyType::ScopeId]);
    })
    .await;
}

/// A mark of a scope as being purged refuses a live scope with nothing written, marks an archived
/// one, which refuses a restore and a create of it from then on, and answers the hash of the marked
/// metadata, which a mark of the scope marked already answers with nothing written. A removal takes
/// the mark away with the metadata, so a create of the id makes a fresh scope.
#[tokio::test]
async fn a_mark_as_being_purged_refuses_a_restore_until_the_removal() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        let key = || record::metadata_key::<Scopes>(repository.clone(), scope_id(1));
        let live_key = key().await.unwrap();
        assert_eq!(
            scope::mark_purging(repository.clone(), scope_id(1))
                .await
                .unwrap(),
            Err(Refused::Live)
        );
        assert_eq!(key().await.unwrap(), live_key);
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let marked = scope::mark_purging(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(key().await.unwrap(), Some(marked));
        assert_eq!(
            scope::mark_purging(repository.clone(), scope_id(1))
                .await
                .unwrap(),
            Ok(marked)
        );
        assert_eq!(key().await.unwrap(), Some(marked));
        assert_eq!(
            scope::restore(repository.clone(), scope_id(1), "release")
                .await
                .unwrap(),
            Err(Refused::Purging)
        );
        assert_eq!(
            scope::create(repository.clone(), scope_id(1), "release", "creator", 7)
                .await
                .unwrap(),
            Err(Refused::Archived)
        );
        assert_eq!(by_id(&repository, 1).await, Some(archived(1)));
        scope::remove(repository.clone(), scope_id(1), marked)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            create(&repository, 1, "again").await.unwrap(),
            live(1, "again")
        );
    })
    .await;
}

/// A check of a purge's mark answers while the scope's metadata key holds the hash the mark
/// answered, fails with `NotFound` once the scope is removed, and refuses a scope a create made
/// again under the id as recreated.
#[tokio::test]
async fn a_check_of_a_mark_refuses_a_scope_removed_or_created_again() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let marked = scope::mark_purging(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let check = || scope::check_marked(repository.clone(), scope_id(1), marked);
        assert_eq!(check().await.unwrap(), Ok(()));
        scope::remove(repository.clone(), scope_id(1), marked)
            .await
            .unwrap()
            .unwrap();
        assert!(check().await.unwrap_err().is_not_found());
        create(&repository, 1, "release").await.unwrap();
        assert_eq!(check().await.unwrap(), Err(Refused::Recreated));
    })
    .await;
}

/// A removal takes the scope's metadata while its key holds the hash the mark answered, and fails
/// with `NotFound` once the scope has no metadata. A scope a create made again under the id is
/// refused as recreated, with its metadata and its name's mapping left as they are.
#[tokio::test]
async fn a_removal_takes_only_the_metadata_its_mark_answered() {
    scoped(async {
        let repository = null_repository().await;
        create(&repository, 1, "release").await.unwrap();
        scope::archive(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let marked = scope::mark_purging(repository.clone(), scope_id(1))
            .await
            .unwrap()
            .unwrap();
        let remove = || scope::remove(repository.clone(), scope_id(1), marked);
        assert_eq!(remove().await.unwrap(), Ok(()));
        assert_eq!(by_id(&repository, 1).await, None);
        assert!(remove().await.unwrap_err().is_not_found());
        create(&repository, 1, "release").await.unwrap();
        assert_eq!(remove().await.unwrap(), Err(Refused::Recreated));
        assert_eq!(by_id(&repository, 1).await, Some(live(1, "release")));
        assert_eq!(
            by_name(&repository, "release").await,
            Some(live(1, "release"))
        );
    })
    .await;
}
