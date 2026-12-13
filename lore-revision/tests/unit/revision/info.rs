// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `revision info`: the repository it reads and the revision it reports there, and the pass of
//! `revision info --delta` that lists the changes inside the links a revision moved, where a
//! cancelled walk fails it rather than reading as a link whose changes cannot be read, whatever
//! failure the walk reports.

use std::sync::Arc;
use std::sync::Mutex;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::branch::store_latest;
use lore_revision::instance::store_current_anchor;
use lore_revision::instance::store_current_anchor_branch;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::repository::metadata_store;
use lore_revision::repository::metadata_store_hash;
use lore_revision::revision::info::InfoOptions;
use lore_revision::revision::info::info_boxed;
use lore_revision::revision::info::send_moved_link_deltas;
use lore_revision::runtime::Cancellation;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;

use crate::branch::null_repository;
use crate::branch::write_line;
use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::revision::resolve::cancelled_by;

/// A context whose call has been cancelled.
fn cancelled_execution() -> Arc<ExecutionContext> {
    let cancellation = Cancellation::new();
    cancellation.cancel();
    cancelled_by(cancellation)
}

/// A pass that fails otherwise while its caller is cancelled, here as the first parent cannot be
/// read, fails as cancelled, and otherwise leaves the changes unlisted.
#[tokio::test]
async fn a_walk_of_the_moved_links_failing_while_cancelled_fails_as_cancelled() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let state = State::new();
            state.set_parent_self(Hash::from([7; 32]));
            let mounts = [RelativePath::new_from_initial_path("a").expect("valid path")];

            let err = LORE_CONTEXT
                .scope(
                    cancelled_execution(),
                    send_moved_link_deltas(&repository, None, &state, &mounts, None),
                )
                .await
                .expect_err("a cancelled pass fails");
            assert!(err.is_cancelled(), "{err:?}");

            send_moved_link_deltas(&repository, None, &state, &mounts, None)
                .await
                .expect("a pass not cancelled leaves the changes unlisted");
        })
        .await;
}

/// The walk from a revision holding nothing to one holding a few files fails as cancelled when
/// its caller is, and lists what it finds when it is not.
#[tokio::test]
async fn a_cancelled_walk_of_the_moved_links_fails_as_cancelled() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let parent = State::new();
            let state = State::new();
            for name in ["a", "b", "c"] {
                let node = Node {
                    flags: NodeFlags::File.bits(),
                    name_hash: hash_string(name),
                    ..Default::default()
                };
                state
                    .node_add(repository.clone(), ROOT_NODE, node, name)
                    .await
                    .expect("Failed to add node");
            }
            let mounts = [RelativePath::new_from_initial_path("a").expect("valid path")];

            let err = LORE_CONTEXT
                .scope(
                    cancelled_execution(),
                    send_moved_link_deltas(
                        &repository,
                        Some(parent.clone()),
                        &state,
                        &mounts,
                        None,
                    ),
                )
                .await
                .expect_err("a cancelled walk fails the pass");
            assert!(err.is_cancelled(), "{err:?}");

            send_moved_link_deltas(&repository, Some(parent), &state, &mounts, None)
                .await
                .expect("the same walk, not cancelled, succeeds");
        })
        .await;
}

/// The revision and the repository of each `RevisionInfo` event a [`recording_execution`] sent.
type SentRevisions = Arc<Mutex<Vec<(RepositoryId, Hash)>>>;

/// A client execution context that records the revision and the repository of each
/// `RevisionInfo` event it sends, and the list it records them in.
fn recording_execution() -> (SentRevisions, Arc<ExecutionContext>) {
    let sent = SentRevisions::default();
    let sink = sent.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if let LoreEvent::RevisionInfo(data) = event {
            sink.lock()
                .expect("the sent revisions")
                .push((data.repository, data.revision));
        }
    }));
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
    ));
    (sent, execution)
}

fn branch_id(byte: u8) -> BranchId {
    BranchId::from([byte; 16])
}

/// An instance on branch 1 at the second of two revisions, and another repository in the same
/// stores whose default branch is branch 2, three revisions long, beside branch 3, two
/// revisions long.
struct TwoRepositories {
    instance: Arc<RepositoryContext>,
    instance_line: Vec<Hash>,
    other_id: RepositoryId,
    default_line: Vec<Hash>,
    other_line: Vec<Hash>,
}

async fn two_repositories() -> TwoRepositories {
    let instance = null_repository().await;
    let instance_line = write_line(&instance, Hash::default(), 1, 2).await;
    store_latest(
        instance.clone(),
        branch_id(1),
        Hash::default(),
        instance_line[1],
        BranchLatestStatus::Convergent,
    )
    .await
    .expect("stores the instance branch latest");
    store_current_anchor_branch(&instance, branch_id(1))
        .await
        .expect("stores the current branch");
    store_current_anchor(&instance, instance_line[1])
        .await
        .expect("stores the current revision");

    let other_id = RepositoryId::from([9; 16]);
    let other = instance.to_link_context(other_id).await;
    let default_line = write_line(&other, Hash::default(), 1, 3).await;
    let other_line = write_line(&other, Hash::default(), 1, 2).await;
    for (branch, latest) in [(2, default_line[2]), (3, other_line[1])] {
        store_latest(
            other.clone(),
            branch_id(branch),
            Hash::default(),
            latest,
            BranchLatestStatus::Convergent,
        )
        .await
        .expect("stores the other repository's branch latest");
    }
    let metadata = metadata_store(
        other.clone(),
        RepositoryMetadata {
            name: "other".to_string(),
            description: String::new(),
            default_branch: branch_id(2),
            default_branch_name: "main".to_string(),
            creator: String::new(),
            created: 0,
        },
    )
    .await
    .expect("stores the other repository's metadata");
    metadata_store_hash(other, metadata)
        .await
        .expect("names the other repository's metadata");

    TwoRepositories {
        instance,
        instance_line,
        other_id,
        default_line,
        other_line,
    }
}

/// The repository and the revision `revision info` reports for `signature` read in
/// `repository`.
async fn reported(
    repositories: &TwoRepositories,
    repository: Option<RepositoryId>,
    signature: Option<String>,
) -> Vec<(RepositoryId, Hash)> {
    let (sent, execution) = recording_execution();
    LORE_CONTEXT
        .scope(
            execution.clone(),
            info_boxed(
                repositories.instance.clone(),
                InfoOptions {
                    signature,
                    delta: false,
                    metadata: false,
                    repository,
                },
            ),
        )
        .await
        .expect("revision info succeeds");
    execution.dispatcher.drain().await;
    sent.lock().expect("the sent revisions").clone()
}

/// Without a repository ID, and with the instance's own, the current revision is reported.
#[tokio::test]
async fn the_instance_repository_reports_its_current_revision() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;
            let current = (repositories.instance.id, repositories.instance_line[1]);

            assert_eq!(reported(&repositories, None, None).await, [current]);
            assert_eq!(
                reported(&repositories, Some(repositories.instance.id), None).await,
                [current],
                "the instance's own ID reads as no ID"
            );
        })
        .await;
}

/// A number naming no branch, read with the instance's own repository ID, is taken on the branch
/// the instance is on, not the default branch.
#[tokio::test]
async fn the_instance_repository_takes_a_number_on_its_current_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;

            assert_eq!(
                reported(
                    &repositories,
                    Some(repositories.instance.id),
                    Some("@1".to_string())
                )
                .await,
                [(repositories.instance.id, repositories.instance_line[0])]
            );
        })
        .await;
}

/// Another repository has no current revision in the instance, so an empty revision names the
/// latest revision of its default branch.
#[tokio::test]
async fn another_repository_reports_its_default_branch_latest() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;

            assert_eq!(
                reported(&repositories, Some(repositories.other_id), None).await,
                [(repositories.other_id, repositories.default_line[2])]
            );
        })
        .await;
}

/// A revision naming no branch, read in another repository, is taken on its default branch.
#[tokio::test]
async fn another_repository_takes_a_revision_without_a_branch_on_its_default_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;
            let other = repositories.other_id;

            for (signature, expected) in [
                ("@2", repositories.default_line[1]),
                ("2", repositories.default_line[1]),
                ("@LATEST", repositories.default_line[2]),
                ("@LATEST~2", repositories.default_line[0]),
            ] {
                assert_eq!(
                    reported(&repositories, Some(other), Some(signature.to_string())).await,
                    [(other, expected)],
                    "{signature}"
                );
            }
        })
        .await;
}

/// A whole hash, or a number on a named branch, reads that revision in another repository.
#[tokio::test]
async fn another_repository_reads_a_hash_or_a_number_on_a_named_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;
            let other = repositories.other_id;

            assert_eq!(
                reported(
                    &repositories,
                    Some(other),
                    Some(repositories.other_line[0].to_string())
                )
                .await,
                [(other, repositories.other_line[0])]
            );
            assert_eq!(
                reported(
                    &repositories,
                    Some(other),
                    Some(format!("{}@2", branch_id(3)))
                )
                .await,
                [(other, repositories.other_line[1])]
            );
        })
        .await;
}

/// A whole hash names its revision without a branch, so it reads in another repository whose
/// default branch can't be read.
#[tokio::test]
async fn a_hash_reads_in_a_repository_without_readable_metadata() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;
            let bare_id = RepositoryId::from([5; 16]);
            let bare = repositories.instance.to_link_context(bare_id).await;
            let line = write_line(&bare, Hash::default(), 1, 1).await;

            assert_eq!(
                reported(&repositories, Some(bare_id), Some(line[0].to_string())).await,
                [(bare_id, line[0])]
            );
        })
        .await;
}

/// A revision that names no branch, in another repository whose default branch can't be read,
/// fails as not found, and reports no revision.
#[tokio::test]
async fn a_revision_without_a_branch_fails_where_the_default_branch_is_unreadable() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repositories = two_repositories().await;
            let bare_id = RepositoryId::from([5; 16]);
            let bare = repositories.instance.to_link_context(bare_id).await;
            write_line(&bare, Hash::default(), 1, 1).await;

            for signature in [None, Some("@1".to_string()), Some("@LATEST".to_string())] {
                let err = info_boxed(
                    repositories.instance.clone(),
                    InfoOptions {
                        signature: signature.clone(),
                        delta: false,
                        metadata: false,
                        repository: Some(bare_id),
                    },
                )
                .await
                .expect_err("the default branch can't be read");
                assert!(err.is_address_not_found(), "{signature:?}: {err:?}");
            }
        })
        .await;
}
