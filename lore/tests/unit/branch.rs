// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore::branch::*;
use lore::interface::LoreEvent;
use lore::interface::LoreString;
use lore::revision_graph::locations::full_context;
use lore::revision_graph::locations::local_write_context;
use lore::storage::store::in_memory_for_tests;
use lore_base::error::Disconnected;
use lore_base::error::InvalidArguments;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_error_set::FfiError;
use lore_revision::branch::BranchError;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_revision::test_util::context_with_state;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_transport::Connection;
use lore_transport::ProtocolError;

use crate::call::test_support::recording_callback;
use crate::revision_graph::support::NamingRevision;
use crate::revision_graph::support::QueryAnswer;
use crate::revision_graph::support::archive;
use crate::revision_graph::support::create_in_store;
use crate::revision_graph::support::hash;
use crate::revision_graph::support::in_setup_context;
use crate::revision_graph::support::new_branch;
use crate::revision_graph::support::new_repository;
use crate::revision_graph::support::store_repository_metadata;
use crate::revision_graph::support::store_with_remote;
use crate::storage::under_globals;

#[test]
fn cascade_scope_maps_each_field_combination() {
    assert!(matches!(
        CascadeScope::new(&LoreString::from(""), 0, "link", "include_links"),
        Ok(CascadeScope::OuterOnly)
    ));
    assert!(matches!(
        CascadeScope::new(&LoreString::from(""), 1, "link", "include_links"),
        Ok(CascadeScope::All)
    ));
    assert!(matches!(
        CascadeScope::new(&LoreString::from("lnk"), 0, "link", "include_links"),
        Ok(CascadeScope::Single(path)) if path == "lnk"
    ));
}

#[test]
fn cascade_scope_rejects_a_path_together_with_include_all() {
    let scope = CascadeScope::new(&LoreString::from("lnk"), 1, "link", "include_links");

    let err = scope.expect_err("a path with include_all must be refused");
    assert!(
        err.to_string().contains("link and include_links"),
        "expected the conflicting fields to be named, got: {err}"
    );
}

/// Runs `archive_impl` of the branch named `feature`, cascading to the layer `layer` where it isn't
/// empty, in a repository with no remote, after `setup` has prepared the repository with the
/// branch's id.
async fn archive_feature<F: Future<Output = ()>>(
    layer: &str,
    setup: impl FnOnce(Arc<RepositoryContext>, BranchId) -> F,
) -> Result<(), BranchError> {
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::no_dispatch(),
    ));
    let layer = LoreString::from(layer);
    LORE_CONTEXT
        .scope(execution, async move {
            let store = in_memory_for_tests("archive").await;
            let repository_id = new_repository();
            let branch = new_branch();
            create_in_store(&store, repository_id, branch, "feature", "creator", hash(2)).await;
            let repository = local_write_context(&store, repository_id);
            setup(repository.clone(), branch).await;
            archive_impl(
                repository,
                LoreBranchArchiveArgs {
                    branch: LoreString::from("feature"),
                    layer,
                    include_layers: 0,
                    link: LoreString::from(""),
                    include_links: 0,
                },
            )
            .await
        })
        .await
}

/// `lore branch archive` of the current branch fails with `DeleteCurrent`.
#[tokio::test]
async fn archive_of_the_current_branch_fails_with_delete_current() {
    let result = archive_feature("", |repository, branch| async move {
        lore_revision::instance::store_current_anchor_branch(&repository, branch)
            .await
            .expect("stores the current branch");
    })
    .await;

    assert!(
        result.as_ref().is_err_and(|err| err.is_delete_current()),
        "got {result:?}"
    );
}

/// `lore branch archive` of the repository's default branch fails with `DeleteDefault`.
#[tokio::test]
async fn archive_of_the_default_branch_fails_with_delete_default() {
    let result = archive_feature("", |repository, branch| async move {
        store_repository_metadata(&repository, branch).await;
    })
    .await;

    assert!(
        result.as_ref().is_err_and(|err| err.is_delete_default()),
        "got {result:?}"
    );
}

/// `lore branch archive` of the default branch with a layer the repository doesn't have fails
/// with the local refusal, `DeleteDefault`, rather than with the layer's failure.
#[tokio::test]
async fn archive_refusal_takes_precedence_over_a_failed_cascade() {
    let result = archive_feature("not-a-layer", |repository, branch| async move {
        store_repository_metadata(&repository, branch).await;
    })
    .await;

    assert!(
        result.as_ref().is_err_and(|err| err.is_delete_default()),
        "got {result:?}"
    );
}

/// `lore branch metadata set --branch` fails with the remote's refusal of the branch lookup, and
/// with `InvalidArguments` where the remote cannot be reached.
#[tokio::test]
async fn metadata_set_fails_with_a_refused_branch_lookup() {
    let invalid_arguments = InvalidArguments {
        reason: String::new(),
    }
    .ffi_code();
    let mut differing = Vec::new();
    for (failure, expected) in [
        (
            ProtocolError::from(NotAuthenticated),
            NotAuthenticated.ffi_code(),
        ),
        (ProtocolError::from(NotAuthorized), NotAuthorized.ffi_code()),
        (ProtocolError::from(Disconnected), invalid_arguments),
    ] {
        let described = format!("{failure:?}");
        let set = under_globals(LoreGlobalArgs::default(), async move {
            let repository = context_with_state(RemoteState::Failed(failure)).await;
            metadata_set_impl(
                repository,
                LoreBranchMetadataSetArgs {
                    branch: LoreString::from("refused"),
                    ..Default::default()
                },
            )
            .await
        })
        .await;
        if set.as_ref().err().map(FfiError::ffi_code) != Some(expected) {
            differing.push(format!("{described}: got {set:?}"));
        }
    }
    assert!(differing.is_empty(), "{differing:#?}");
}

/// `lore branch metadata set --branch` fails as internal where the remote's query for the branch
/// fails, not as an invalid branch argument.
#[tokio::test]
async fn metadata_set_fails_with_a_failed_query_of_the_branch() {
    let set = under_globals(LoreGlobalArgs::default(), async {
        let connection = Connection::detached_revision(
            Vec::new(),
            Ok(()),
            Default::default(),
            NamingRevision::new(QueryAnswer::SlowDown),
        );
        let repository = context_with_state(RemoteState::Connected(connection)).await;
        metadata_set_impl(
            repository,
            LoreBranchMetadataSetArgs {
                branch: LoreString::from("feature"),
                ..Default::default()
            },
        )
        .await
    })
    .await;

    assert!(
        set.as_ref().is_err_and(|err| err.is_internal()),
        "got {set:?}"
    );
}

/// `lore branch metadata set --branch` fails with the store's error where the local store fails to
/// read the branch's name, not as an invalid branch argument.
#[tokio::test]
async fn metadata_set_fails_with_a_failed_read_of_the_branch_name() {
    let set = under_globals(LoreGlobalArgs::default(), async {
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let failing = HookedStore::wrap(
            mutable,
            |call, _, key_type| match (call, key_type) {
                (StoreCall::Load, KeyType::BranchId) => Err(StoreError::from(Disconnected)),
                _ => Ok(()),
            },
            None,
        );
        let repository = Arc::new(RepositoryContext::new_null_context(
            immutable,
            failing,
            allow_all_repositories(),
        ));
        metadata_set_impl(
            repository,
            LoreBranchMetadataSetArgs {
                branch: LoreString::from("feature"),
                ..Default::default()
            },
        )
        .await
    })
    .await;

    assert_eq!(
        set.as_ref().err().map(FfiError::ffi_code),
        Some(Disconnected.ffi_code()),
        "got {set:?}"
    );
}

/// What [`archive_over_remote`] observed of an archive of `feature`.
struct ArchiveOverRemote {
    result: Result<(), BranchError>,
    /// The `local` and `remote` fields of each `BranchArchive` event sent, in order.
    archived: Vec<(u8, u8)>,
    /// The branch each delete sent to the remote asked for.
    deletes: Vec<BranchId>,
    /// Whether the local store still holds `feature` under its name after the archive.
    held_locally: bool,
}

/// Runs `run` on a context over a repository whose local store holds the branch `feature`, with a
/// remote whose revision service answers branch queries as `query` says of the branch's id, under
/// globals with `dry_run`.
async fn archive_over_remote<F: Future<Output = Result<(), BranchError>>>(
    dry_run: u8,
    query: impl FnOnce(BranchId) -> QueryAnswer,
    run: impl FnOnce(Arc<RepositoryContext>, BranchId) -> F,
) -> ArchiveOverRemote {
    archive_over_remote_held(dry_run, query, true, run).await
}

/// [`archive_over_remote`], where the local store names `feature` only where `named_locally`:
/// otherwise the local store holds it archived, and only the remote's mapping names it.
async fn archive_over_remote_held<F: Future<Output = Result<(), BranchError>>>(
    dry_run: u8,
    query: impl FnOnce(BranchId) -> QueryAnswer,
    named_locally: bool,
    run: impl FnOnce(Arc<RepositoryContext>, BranchId) -> F,
) -> ArchiveOverRemote {
    let repository = new_repository();
    let branch = new_branch();
    let service = NamingRevision::new(query(branch));
    let store = store_with_remote(repository, service.clone()).await;
    create_in_store(&store, repository, branch, "feature", "creator", hash(2)).await;
    if !named_locally {
        archive(&store, repository, branch, "feature").await;
    }
    // Without the repository's metadata stored locally, the default-branch check asks the remote's
    // repository service, which the test's connection never answers.
    in_setup_context(store_repository_metadata(
        &local_write_context(&store, repository),
        new_branch(),
    ))
    .await;

    let (events, callback) = recording_callback();
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs {
            dry_run,
            ..Default::default()
        },
        EventDispatcher::new(callback),
    ));
    let result = LORE_CONTEXT
        .scope(execution.clone(), async {
            let context = full_context(&store, repository, store.remote.as_ref())
                .await
                .expect("connects to the test's remote");
            run(context, branch).await
        })
        .await;
    execution.dispatcher.drain().await;

    let held_locally = in_setup_context(lore_revision::branch::archives_locally(
        local_write_context(&store, repository),
        branch,
    ))
    .await
    .expect("reads the local store");
    let archived = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            LoreEvent::BranchArchive(data) => Some((data.local, data.remote)),
            _ => None,
        })
        .collect();
    let deletes = service.deletes.lock().unwrap().clone();
    ArchiveOverRemote {
        result,
        archived,
        deletes,
        held_locally,
    }
}

/// The arguments of `lore branch archive feature`.
fn archive_feature_args() -> LoreBranchArchiveArgs {
    LoreBranchArchiveArgs {
        branch: LoreString::from("feature"),
        layer: LoreString::from(""),
        include_layers: 0,
        link: LoreString::from(""),
        include_links: 0,
    }
}

/// A dry run of `lore branch archive` of a branch the local store and the remote hold sends no
/// delete to the remote, archives nothing locally, and reports both as where the archive would
/// reach the branch.
#[tokio::test]
async fn archive_dry_run_sends_no_delete_to_the_remote() {
    let archive = archive_over_remote(1, QueryAnswer::Record, |context, _| {
        archive_impl(context, archive_feature_args())
    })
    .await;

    assert!(archive.result.is_ok(), "got {:?}", archive.result);
    assert_eq!(archive.deletes, [], "a dry run sent a delete to the remote");
    assert!(archive.held_locally, "a dry run archived the local branch");
    assert_eq!(archive.archived, [(1, 1)]);
}

/// A dry run of `lore branch archive` of a branch the remote doesn't hold reports the local store
/// alone as where the archive would reach the branch.
#[tokio::test]
async fn archive_dry_run_of_a_branch_the_remote_lacks_reports_the_local_store() {
    let archive = archive_over_remote(
        1,
        |_| QueryAnswer::NotFound,
        |context, _| archive_impl(context, archive_feature_args()),
    )
    .await;

    assert!(archive.result.is_ok(), "got {:?}", archive.result);
    assert_eq!(archive.deletes, []);
    assert!(archive.held_locally);
    assert_eq!(archive.archived, [(1, 0)]);
}

/// A dry run of `lore branch archive` of a branch only the remote's mapping names sends no delete
/// to the remote, and reports the remote alone as where the archive would reach the branch.
#[tokio::test]
async fn archive_dry_run_of_a_branch_only_the_remote_names_reports_the_remote() {
    let archive = archive_over_remote_held(1, QueryAnswer::Record, false, |context, _| {
        archive_impl(context, archive_feature_args())
    })
    .await;

    assert!(archive.result.is_ok(), "got {:?}", archive.result);
    assert_eq!(archive.deletes, [], "a dry run sent a delete to the remote");
    assert_eq!(archive.archived, [(0, 1)]);
}

/// A dry run of `lore branch archive` whose query of the remote fails fails with the query's error,
/// sends no delete, and sends no `BranchArchive` event.
#[tokio::test]
async fn archive_dry_run_whose_remote_query_fails_fails_and_reports_nothing() {
    let archive = archive_over_remote(
        1,
        |_| QueryAnswer::SlowDown,
        |context, _| archive_impl(context, archive_feature_args()),
    )
    .await;

    assert!(
        archive.result.as_ref().is_err_and(|err| err.is_slow_down()),
        "got {:?}",
        archive.result
    );
    assert_eq!(archive.deletes, []);
    assert!(archive.held_locally);
    assert_eq!(
        archive.archived,
        [],
        "a dry run without an answer reported a place"
    );
}

/// `lore branch archive` of a branch the local store and the remote hold archives it in both, and
/// reports both.
#[tokio::test]
async fn archive_reaches_the_local_store_and_the_remote() {
    let mut archived_branch = None;
    let archive = archive_over_remote(0, QueryAnswer::Record, |context, branch| {
        archived_branch = Some(branch);
        archive_impl(context, archive_feature_args())
    })
    .await;

    assert!(archive.result.is_ok(), "got {:?}", archive.result);
    assert_eq!(archive.deletes, Vec::from_iter(archived_branch));
    assert!(!archive.held_locally, "the archive left the local branch");
    assert_eq!(archive.archived, [(1, 1)]);
}

/// The archive of a branch in the layers and links a dry run of `lore branch archive` cascades to
/// archives nothing in them, locally or on their remotes, where the same cascade without a dry run
/// archives it in both. Neither sends a `BranchArchive` event: the outer archive reports it.
#[tokio::test]
async fn archive_cascade_dry_run_archives_nothing() {
    for dry_run in [1, 0] {
        let mut archived_branch = None;
        let archive = archive_over_remote(dry_run, QueryAnswer::Record, |context, branch| {
            archived_branch = Some(branch);
            async move {
                archive_in_repositories(vec![context], branch).await;
                Ok(())
            }
        })
        .await;

        if dry_run != 0 {
            assert_eq!(archive.deletes, [], "a dry run sent a delete to the remote");
            assert!(archive.held_locally, "a dry run archived the local branch");
        } else {
            assert_eq!(archive.deletes, Vec::from_iter(archived_branch));
            assert!(!archive.held_locally);
        }
        assert_eq!(
            archive.archived,
            [],
            "dry_run {dry_run}: the cascade sent an event"
        );
    }
}

/// The C API refuses `branch protect` and `branch unprotect` under `--offline` with `NoRemote`
/// without emitting a protect/unprotect event or modifying the branch.
#[tokio::test(flavor = "multi_thread")]
async fn offline_protect_and_unprotect_are_no_remote() {
    use lore::repository::LoreRepositoryCreateArgs;
    use lore::repository::LoreVfsType;
    use lore_base::error::NoRemote;
    use lore_revision::event::LoreEvent;
    use lore_revision::repository::LoreSharedStoreMode;
    use parking_lot::Mutex;

    let dir = lore_base::test_util::TempDir::new("lore-offline-branch-protect-");
    let offline_globals = || LoreGlobalArgs {
        repository_path: dir.path().into(),
        offline: 1,
        ..Default::default()
    };

    let created = lore::repository::create(
        offline_globals(),
        LoreRepositoryCreateArgs {
            repository_url: LoreString::from("lore://127.0.0.1:1/project"),
            id: LoreString::default(),
            description: LoreString::default(),
            vfs: LoreVfsType::default(),
            use_shared_store: LoreSharedStoreMode::Disabled,
            shared_store_path: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "creating repository offline");

    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = |events: Arc<Mutex<Vec<String>>>| {
        Some(Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchProtect(data) => events.lock().push(format!("protect:{}", data.name)),
            LoreEvent::BranchUnprotect(data) => {
                events.lock().push(format!("unprotect:{}", data.name));
            }
            _ => {}
        }) as Box<_>)
    };

    let protected = protect(
        offline_globals(),
        LoreBranchProtectArgs {
            branch: LoreString::from("main"),
        },
        capture(events.clone()),
    )
    .await;
    let unprotected = unprotect(
        offline_globals(),
        LoreBranchUnprotectArgs {
            branch: LoreString::from("main"),
        },
        capture(events.clone()),
    )
    .await;
    let missing_protected = protect(
        offline_globals(),
        LoreBranchProtectArgs {
            branch: LoreString::from("does-not-exist"),
        },
        capture(events.clone()),
    )
    .await;
    let missing_unprotected = unprotect(
        offline_globals(),
        LoreBranchUnprotectArgs {
            branch: LoreString::from("does-not-exist"),
        },
        capture(events.clone()),
    )
    .await;

    assert_eq!(protected, NoRemote.ffi_code(), "protect");
    assert_eq!(unprotected, NoRemote.ffi_code(), "unprotect");
    assert_eq!(
        missing_protected,
        NoRemote.ffi_code(),
        "protect unknown branch offline"
    );
    assert_eq!(
        missing_unprotected,
        NoRemote.ffi_code(),
        "unprotect unknown branch offline"
    );
    assert!(
        events.lock().is_empty(),
        "offline protect/unprotect must not emit BranchProtect/BranchUnprotect events: {:?}",
        *events.lock()
    );

    let protect_entry: Arc<Mutex<Option<lore_revision::interface::LoreMetadata>>> =
        Arc::new(Mutex::new(None));
    let capture_metadata = {
        let protect_entry = protect_entry.clone();
        Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::Metadata(data) = event
                && data.key.as_str() == "protect"
            {
                *protect_entry.lock() = Some(data.value.clone());
            }
        }) as Box<_>)
    };
    let meta_status = metadata_get(
        offline_globals(),
        LoreBranchMetadataGetArgs {
            branch: LoreString::from("main"),
            key: LoreString::from("protect"),
        },
        capture_metadata,
    )
    .await;
    assert_eq!(meta_status, 0, "branch metadata get offline");
    assert_eq!(
        *protect_entry.lock(),
        Some(lore_revision::interface::LoreMetadata::Boolean(0)),
        "offline protect must leave main unprotected"
    );
}
