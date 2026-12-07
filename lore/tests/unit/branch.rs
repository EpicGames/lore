// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore::branch::*;
use lore::interface::LoreString;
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
use lore_revision::test_util::context_with_state;
use lore_transport::ProtocolError;

use crate::revision_graph::support::create_in_store;
use crate::revision_graph::support::hash;
use crate::revision_graph::support::new_branch;
use crate::revision_graph::support::new_repository;
use crate::revision_graph::support::store_repository_metadata;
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
