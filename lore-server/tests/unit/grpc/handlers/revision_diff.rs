// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::str::FromStr;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::PathType;
use lore_revision::change;
use lore_revision::diff;
use lore_revision::link;
use lore_revision::link::LinkFlags;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::util::collect_stream::collect_stream_with_summary;
use lore_revision::util::path::RelativePath;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::path_diff::map_to_path_diff;
use lore_storage::hash::hash_string;
use rand::random;

use crate::store::test_support::test_store_create;
use crate::util::test_support::HostOnlyAuthorizer;
use crate::util::test_support::allow_all_authorizer;

/// Serialize a single-file revision, returning its signature. No branch
/// push: the diff walk resolves states by hash.
async fn write_file_revision(
    repository: &Arc<RepositoryContext>,
    name: &str,
    contents: &[u8],
) -> Hash {
    let write_token = get_write_token();
    let state = state::State::new();
    state.set_revision_number(1);
    let address = lore_revision::immutable::write(
        repository.clone(),
        lore_storage::Context::default(),
        bytes::Bytes::copy_from_slice(contents),
        lore_storage::WriteOptions::default(),
    )
    .await
    .expect("write file content");
    let node = Node {
        flags: NodeFlags::File.bits(),
        name_hash: hash_string(name),
        address,
        ..Default::default()
    };
    state
        .node_add(repository.clone(), ROOT_NODE, node, name)
        .await
        .expect("add file node");
    state
        .serialize(repository.clone(), &write_token)
        .await
        .expect("serialize linked state")
}

/// Serialize a parent revision holding a single link, registered in the
/// link registry the way a real commit does.
async fn write_parent_revision_with_link(
    repository: &Arc<RepositoryContext>,
    link_name: &str,
    link_repository: RepositoryId,
    link_revision: Hash,
) -> Hash {
    write_parent_revision_with_link_on(
        repository,
        link_name,
        link_repository,
        BranchId::default(),
        link_revision,
    )
    .await
}

/// [`write_parent_revision_with_link`] with the link reading `link_branch`.
async fn write_parent_revision_with_link_on(
    repository: &Arc<RepositoryContext>,
    link_name: &str,
    link_repository: RepositoryId,
    link_branch: BranchId,
    link_revision: Hash,
) -> Hash {
    let write_token = get_write_token();
    let state = state::State::new();
    state.set_revision_number(1);
    let link_node = Node {
        flags: NodeFlags::Link.bits(),
        child: ROOT_NODE,
        address: Address {
            hash: link_revision,
            context: link_repository.into(),
        },
        name_hash: hash_string(link_name),
        ..Default::default()
    };
    let node_id: NodeID = state
        .node_add(repository.clone(), ROOT_NODE, link_node, link_name)
        .await
        .expect("add link node");
    state
        .link_add(
            repository.clone(),
            link_repository,
            link_branch,
            link_revision,
            node_id,
            LinkFlags::NoFlags,
        )
        .await
        .expect("register link");
    state
        .serialize(repository.clone(), &write_token)
        .await
        .expect("serialize parent state")
}

async fn write_parent_revision_without_link(repository: &Arc<RepositoryContext>) -> Hash {
    write_file_revision(repository, "README.txt", b"baseline\n").await
}

async fn compare_pins(
    repository: &Arc<RepositoryContext>,
    from: Hash,
    to: Hash,
) -> Vec<link::LinkPinChange> {
    let state_from = State::deserialize(repository.clone(), from)
        .await
        .expect("from state");
    let state_to = State::deserialize(repository.clone(), to)
        .await
        .expect("to state");
    link::diff_link_branches(repository.clone(), &state_from, &state_to)
        .await
        .expect("compare link pins")
}

async fn collect_diff(
    repository: Arc<RepositoryContext>,
    from: Hash,
    to: Hash,
) -> Vec<lore_revision::change::NodeChange> {
    collect_diff_at(repository, from, to, None).await
}

async fn collect_diff_at(
    repository: Arc<RepositoryContext>,
    from: Hash,
    to: Hash,
    paths: Option<Vec<RelativePath>>,
) -> Vec<lore_revision::change::NodeChange> {
    let state_from = State::deserialize(repository.clone(), from)
        .await
        .expect("deserialize from state");
    let state_to = State::deserialize(repository.clone(), to)
        .await
        .expect("deserialize to state");
    let (_, changes) = collect_stream_with_summary(|tx| {
        diff::diff_revision_paths(repository, state_from, state_to, paths, tx)
    })
    .await
    .expect("diff states");
    changes
}

/// Over real linked states: a pin move surfaces the link node and the linked
/// repository's file change under the mount path, each stamped with the
/// linked partition.
#[tokio::test]
async fn pin_move_surfaces_linked_content_with_partition() {
    let parent_id = random::<Context>();
    let linked_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                parent_id.into(),
                allow_all_repositories(),
            ));
            let linked = Arc::new(parent.to_server_context(linked_id.into()));

            let link_v1 = write_file_revision(&linked, "a.txt", b"v1\n").await;
            let link_v2 = write_file_revision(&linked, "a.txt", b"v2\n").await;
            assert_ne!(link_v1, link_v2, "linked revisions must differ");

            let parent_v1 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v1).await;
            let parent_v2 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v2).await;

            let mut changes = collect_diff(parent.clone(), parent_v1, parent_v2).await;
            change::sort_by_path(&mut changes);
            let mut mapped = Vec::new();
            for change in &changes {
                mapped.push(
                    map_to_path_diff(change, parent.id)
                        .await
                        .expect("every change maps to a diff"),
                );
            }
            let linked_partition = bytes::Bytes::from(RepositoryId::from(linked_id));
            let summary: Vec<(String, i32, bytes::Bytes)> = mapped
                .iter()
                .map(|diff| {
                    let to = diff.to.as_ref().expect("a moved pin keeps both sides");
                    (to.path.clone(), to.r#type, diff.link_partition.clone())
                })
                .collect();
            assert_eq!(
                summary,
                vec![
                    (
                        "linked".to_string(),
                        PathType::Link as i32,
                        linked_partition.clone()
                    ),
                    (
                        "linked/a.txt".to_string(),
                        PathType::File as i32,
                        linked_partition
                    ),
                ],
            );
        })
        .await;
}

/// A diff of exactly a link's mount reports the link's move there, the same to a caller who may
/// read the linked repository and to one who may not, and a diff of a path inside the mount reports
/// only what moved there.
#[tokio::test]
async fn a_diff_of_a_mount_reports_the_link_moved_there() {
    let parent_id = random::<Context>();
    let linked_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                parent_id.into(),
                allow_all_repositories(),
            ));
            let linked = Arc::new(parent.to_server_context(linked_id.into()));
            let link_v1 = write_file_revision(&linked, "a.txt", b"v1\n").await;
            let link_v2 = write_file_revision(&linked, "a.txt", b"v2\n").await;
            let parent_v1 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v1).await;
            let parent_v2 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v2).await;
            let forbidden = RepositoryId::from(linked_id);
            let host_only = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                parent_id.into(),
                Arc::new(move |id| id != forbidden),
            ));

            for (scope, reader_paths, host_only_paths) in [
                ("linked", vec!["linked", "linked/a.txt"], vec!["linked"]),
                ("linked/a.txt", vec!["linked/a.txt"], vec![]),
            ] {
                for (caller, repository, expected) in [
                    ("reader", parent.clone(), reader_paths),
                    ("host-only", host_only.clone(), host_only_paths),
                ] {
                    let mut changes = collect_diff_at(
                        repository,
                        parent_v1,
                        parent_v2,
                        Some(vec![
                            RelativePath::from_str(scope).expect("a relative path"),
                        ]),
                    )
                    .await;
                    change::sort_by_path(&mut changes);
                    let paths: Vec<String> = changes
                        .iter()
                        .map(|change| change.path().to_string())
                        .collect();
                    assert_eq!(
                        paths, expected,
                        "a diff of {scope}, for the {caller} caller"
                    );
                }
            }
        })
        .await;
}

/// A caller not authorized for the linked repository must not learn its
/// paths: the walk stops at the link node instead of descending.
#[tokio::test]
async fn unauthorized_link_is_not_descended() {
    let parent_id = random::<Context>();
    let linked_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                parent_id.into(),
                allow_all_repositories(),
            ));
            let linked = Arc::new(parent.to_server_context(linked_id.into()));

            let link_v1 = write_file_revision(&linked, "a.txt", b"v1\n").await;
            let link_v2 = write_file_revision(&linked, "a.txt", b"v2\n").await;
            let parent_v1 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v1).await;
            let parent_v2 =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v2).await;

            let forbidden = RepositoryId::from(linked_id);
            let restricted = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                parent_id.into(),
                Arc::new(move |id| id != forbidden),
            ));

            let changes = collect_diff(restricted.clone(), parent_v1, parent_v2).await;
            let paths: Vec<String> = changes
                .iter()
                .map(|change| change.path().to_string())
                .collect();
            assert_eq!(
                paths,
                vec!["linked".to_string()],
                "an unauthorized link is reported as a single entry for the \
                     mount path, with nothing from inside it",
            );
            assert!(
                !paths.iter().any(|path| path.contains('/')),
                "no path from inside the linked repository may leak: {paths:?}",
            );
        })
        .await;
}

/// A link added, removed, or left untouched contributes no pin change:
/// the first two already reach the consumer from the content walk.
#[tokio::test]
async fn registry_comparison_classifies_add_remove_and_unchanged() {
    let parent_id = random::<Context>();
    let linked_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                parent_id.into(),
                allow_all_repositories(),
            ));
            let linked = Arc::new(parent.to_server_context(linked_id.into()));

            let link_v1 = write_file_revision(&linked, "a.txt", b"v1\n").await;
            let without_link = write_parent_revision_without_link(&parent).await;
            let with_link =
                write_parent_revision_with_link(&parent, "linked", linked_id.into(), link_v1).await;

            let added = compare_pins(&parent, without_link, with_link).await;
            assert!(
                added.is_empty(),
                "adding a link is not a pin change: {added:?}"
            );

            let removed = compare_pins(&parent, with_link, without_link).await;
            assert!(
                removed.is_empty(),
                "removing a link is not a pin change: {removed:?}",
            );

            let unchanged = compare_pins(&parent, with_link, with_link).await;
            assert!(unchanged.is_empty(), "{unchanged:?}");
        })
        .await;
}

#[tokio::test]
async fn a_cancelled_request_answers_cancelled() {
    let repository_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    let status = LORE_CONTEXT
        .scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository_id.into(),
                lore_revision::state::allow_all_repositories(),
            ));
            let from = write_file_revision(&repository, "a.txt", b"v1\n").await;
            let to = write_file_revision(&repository, "a.txt", b"v2\n").await;

            let mut request = tonic::Request::new(lore_proto::RevisionDiffRequest {
                revision_from: from.into(),
                revision_to: to.into(),
            });
            request.metadata_mut().insert_bin(
                lore_transport::grpc::REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository_id.data()),
            );

            let cancellation = lore_revision::runtime::Cancellation::new();
            cancellation.cancel();
            lore_server::util::core_hop::with_request_cancellation(
                cancellation,
                lore_server::grpc::handlers::revision_diff::handler(
                    request,
                    immutable_store,
                    mutable_store,
                    Arc::new(
                        lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer,
                    ),
                ),
            )
            .await
            .expect_err("a cancelled request stops before it answers")
        })
        .await;

    assert_eq!(status.code(), tonic::Code::Cancelled, "{status:?}");
}

/// The entries a legacy `RevisionDiff` from `from` to `to` reports at `path` to a caller
/// `authorizer` admits.
async fn legacy_diffs_at(
    repository: &Arc<RepositoryContext>,
    authorizer: Arc<dyn lore_server::authnz::repository_authorizer::RepositoryAuthorizer>,
    from: Hash,
    to: Hash,
    path: &str,
) -> Vec<lore_proto::PathDiff> {
    let mut request = tonic::Request::new(lore_proto::RevisionDiffRequest {
        revision_from: from.into(),
        revision_to: to.into(),
    });
    request.metadata_mut().insert_bin(
        lore_transport::grpc::REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.id.data()),
    );
    lore_server::grpc::handlers::revision_diff::handler(
        request,
        repository.immutable_store(),
        repository.mutable_store.clone(),
        authorizer,
    )
    .await
    .expect("revision diff")
    .into_inner()
    .diffs
    .into_iter()
    .filter(|diff| {
        diff.to
            .as_ref()
            .or(diff.from.as_ref())
            .is_some_and(|side| side.path == path)
    })
    .collect()
}

/// A link that moves its pin, its branch or both is reported once at its mount, each side with its
/// own tracking, the same to a caller who may read the linked repository and to one who may not.
#[tokio::test]
async fn a_moved_link_is_reported_once_to_every_caller() {
    let parent_id = random::<Context>();
    let linked_id = random::<Context>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("create stores");

    #[allow(clippy::large_futures)]
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                parent_id.into(),
                allow_all_repositories(),
            ));
            let linked = Arc::new(parent.to_server_context(linked_id.into()));
            let linked_id = RepositoryId::from(linked_id);

            let link_v1 = write_file_revision(&linked, "a.txt", b"v1\n").await;
            let link_v2 = write_file_revision(&linked, "a.txt", b"v2\n").await;
            let other_branch = BranchId::from(uuid::Uuid::now_v7());
            let at = async |branch, pin| {
                write_parent_revision_with_link_on(&parent, "linked", linked_id, branch, pin).await
            };
            let pinned = at(BranchId::default(), link_v1).await;
            let repinned = at(BranchId::default(), link_v2).await;
            let rebranched = at(other_branch, link_v1).await;
            let repinned_and_rebranched = at(other_branch, link_v2).await;

            let side = |pin: Hash, tracking: bool| {
                Some(lore_proto::Path {
                    path: "linked".to_string(),
                    address: Address {
                        hash: pin,
                        context: linked_id.into(),
                    }
                    .into(),
                    r#type: PathType::Link as i32,
                    tracking,
                })
            };
            for (case, to, pin_to, tracking_to) in [
                ("the pin moves", repinned, link_v2, true),
                ("only the branch moves", rebranched, link_v1, false),
                (
                    "the pin and the branch move",
                    repinned_and_rebranched,
                    link_v2,
                    false,
                ),
            ] {
                let expected = vec![lore_proto::PathDiff {
                    from: side(link_v1, true),
                    to: side(pin_to, tracking_to),
                    automerged: false,
                    link_partition: bytes::Bytes::from(linked_id),
                    tracking: tracking_to,
                }];
                for (caller, authorizer) in [
                    ("reader", allow_all_authorizer()),
                    ("host-only", Arc::new(HostOnlyAuthorizer) as _),
                ] {
                    assert_eq!(
                        legacy_diffs_at(&parent, authorizer, pinned, to, "linked").await,
                        expected,
                        "{case}, for the {caller} caller",
                    );
                }
            }
        })
        .await;
}
