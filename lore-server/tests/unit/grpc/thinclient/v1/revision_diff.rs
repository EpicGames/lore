// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::thin_client::v1 as thin_client_v1;
use lore_proto::lore::thin_client::v1::RevisionDiffRequest;
use lore_proto::lore::thin_client::v1::RevisionDiffResponse;
use lore_proto::lore::thin_client::v1::revision_diff_request::QueryFrom;
use lore_proto::lore::thin_client::v1::revision_diff_request::QueryTo;
use lore_proto::lore::thin_client::v1::revision_diff_response::Payload;
use lore_revision::branch;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::link::LinkFlags;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state;
use lore_revision::state::allow_all_repositories;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::branch_push;
use lore_server::grpc::handlers::branch_push::PushHandler;
use lore_server::grpc::handlers::branch_push::PushReport;
use lore_server::grpc::server::RevisionListAcceleration;
use lore_server::grpc::thinclient::v1::helpers::PartitionTable;
use lore_server::grpc::thinclient::v1::revision_diff::*;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::hash::hash_string;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::store::test_support::test_store_create;
use crate::util::test_support::HostOnlyAuthorizer;

fn allow_all() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(AllowAllRepositoryAuthorizer)
}

fn make_request(
    repository: RepositoryId,
    from: QueryFrom,
    to: QueryTo,
    autoresolve: bool,
) -> Request<RevisionDiffRequest> {
    let mut request = Request::new(RevisionDiffRequest {
        query_from: Some(from),
        query_to: Some(to),
        autoresolve,
    });
    request.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
    );
    request
}

/// Push a revision on `branch_id` with `files` as direct File nodes
/// under root. Each file's `bytes` is written into the immutable
/// store and its CAS address and size attached to the node; revisions sharing
/// the same bytes share the same address (so the diff layer sees an
/// unchanged file as Keep, not Modify).
async fn push_revision(
    repository: &Arc<RepositoryContext>,
    branch_id: BranchId,
    parent: Hash,
    revision_number: u64,
    files: &[(&str, &[u8])],
) -> Hash {
    push_merge_revision(
        repository,
        branch_id,
        parent,
        Hash::default(),
        revision_number,
        files,
    )
    .await
}

/// `push_revision` with a second parent, as a merge revision has.
async fn push_merge_revision(
    repository: &Arc<RepositoryContext>,
    branch_id: BranchId,
    parent: Hash,
    parent_other: Hash,
    revision_number: u64,
    files: &[(&str, &[u8])],
) -> Hash {
    push_linked_revision(
        repository,
        branch_id,
        [parent, parent_other],
        revision_number,
        files,
        None,
    )
    .await
}

/// `push_merge_revision` with a link at path `link.0`, at most one directory
/// deep, mounting node `link.3` of repository `link.1` at revision `link.2`.
async fn push_linked_revision(
    repository: &Arc<RepositoryContext>,
    branch_id: BranchId,
    parents: [Hash; 2],
    revision_number: u64,
    files: &[(&str, &[u8])],
    link: Option<(&str, RepositoryId, Hash, NodeID)>,
) -> Hash {
    push_linked_revision_reading(
        repository,
        branch_id,
        parents,
        revision_number,
        files,
        link,
        BranchId::default(),
    )
    .await
}

/// [`push_linked_revision`] with the link reading `link_branch`.
async fn push_linked_revision_reading(
    repository: &Arc<RepositoryContext>,
    branch_id: BranchId,
    [parent, parent_other]: [Hash; 2],
    revision_number: u64,
    files: &[(&str, &[u8])],
    link: Option<(&str, RepositoryId, Hash, NodeID)>,
    link_branch: BranchId,
) -> Hash {
    let write_token = get_write_token();
    let mut metadata = Metadata::new();
    metadata.set_branch(branch_id).expect("set branch");
    let metadata_hash = metadata
        .serialize(repository.clone())
        .await
        .expect("serialize metadata");
    let state = state::State::new();
    state.set_parent_self(parent);
    state.set_parent_other(parent_other);
    state.set_revision_number(revision_number);
    state.set_metadata_hash(metadata_hash);
    for (name, bytes) in files {
        let address = lore_revision::immutable::write(
            repository.clone(),
            lore_storage::Context::default(),
            bytes::Bytes::copy_from_slice(bytes),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("immutable::write");
        let node = Node {
            flags: NodeFlags::File.bits(),
            name_hash: hash_string(name),
            address,
            size: bytes.len() as u64,
            ..Default::default()
        };
        state
            .node_add(repository.clone(), ROOT_NODE, node, name)
            .await
            .expect("node_add");
    }
    if let Some((path, link_repository, link_revision, mount_source)) = link {
        let (parent, name) = match path.split_once('/') {
            Some((directory, name)) => {
                let node = Node {
                    name_hash: hash_string(directory),
                    ..Default::default()
                };
                let directory_id = state
                    .node_add(repository.clone(), ROOT_NODE, node, directory)
                    .await
                    .expect("add directory node");
                (directory_id, name)
            }
            None => (ROOT_NODE, path),
        };
        let node = Node {
            flags: NodeFlags::Link.bits(),
            child: mount_source,
            address: Address {
                hash: link_revision,
                context: link_repository.into(),
            },
            name_hash: hash_string(name),
            ..Default::default()
        };
        let node_id = state
            .node_add(repository.clone(), parent, node, name)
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
    }
    let serialized = state
        .serialize(repository.clone(), &write_token)
        .await
        .expect("serialize state");
    branch_push::push(
        repository.clone(),
        None,
        branch_id,
        serialized,
        crate::util::test_support::PUSH_ANY,
        true,
        false,
        DEFAULT_HISTORY_STEP_SIZE,
        lore_server::grpc::server::RevisionListAcceleration::default(),
        &mut PushReport::new(
            PushHandler::Legacy,
            Default::default(),
            branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        ),
    )
    .await
    .expect("push")
    .revision
}

async fn create_branch(
    repository: &Arc<RepositoryContext>,
    name: &str,
    stack: Vec<BranchPoint>,
) -> BranchId {
    let write_token = get_write_token();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    branch::create(
        repository.clone(),
        &write_token,
        branch_id,
        name,
        if stack.is_empty() {
            branch::default_category()
        } else {
            branch::personal_category()
        },
        "creator",
        1,
        stack,
        false,
        false,
    )
    .await
    .expect("create branch");
    branch_id
}

async fn collect(
    response: Response<RevisionDiffStream>,
) -> Vec<Result<RevisionDiffResponse, Status>> {
    response.into_inner().collect().await
}

#[tokio::test]
async fn unset_query_from_returns_invalid_argument() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let mut request = Request::new(RevisionDiffRequest {
            query_from: None,
            query_to: Some(QueryTo::SignatureTo(Hash::default().into())),
            autoresolve: false,
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        let err = match handler(
            request,
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        {
            Ok(_) => panic!("missing query_from must fail"),
            Err(err) => err,
        };
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }))
    .await;
}

#[tokio::test]
async fn identical_revisions_return_header_only() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("a.txt", b"hello".as_slice())],
        )
        .await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(rev.into()),
                QueryTo::SignatureTo(rev.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        assert_eq!(items.len(), 1);
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header, got {other:?}"),
        };
        assert_eq!(Hash::from(header.signature_from.as_ref()), rev);
        assert_eq!(Hash::from(header.signature_to.as_ref()), rev);
        assert!(header.identifier_base.is_none());
        assert!(header.signature_base.is_none());
    }))
    .await;
}

#[tokio::test]
async fn same_branch_two_way_diff_streams_changes_no_base() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let rev1 = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("a.txt", b"v1".as_slice())],
        )
        .await;
        let rev2 = push_revision(
            &repository_context,
            main,
            rev1,
            2,
            &[("a.txt", b"v1".as_slice()), ("b.txt", b"new".as_slice())],
        )
        .await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(rev1.into()),
                QueryTo::SignatureTo(rev2.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header first, got {other:?}"),
        };
        // 2-way: no base.
        assert!(header.identifier_base.is_none());
        assert!(header.signature_base.is_none());

        let changes: Vec<&thin_client_v1::DiffChange> = items[1..]
            .iter()
            .filter_map(|item| match &item.payload {
                Some(Payload::Change(c)) => Some(c),
                Some(Payload::Conflict(_)) => panic!("no conflicts expected in 2-way"),
                _ => None,
            })
            .collect();
        // b.txt was added between rev1 and rev2.
        assert!(
            changes
                .iter()
                .any(|c| c.path == "b.txt" && c.action == thin_client_v1::Action::Add as i32),
            "expected b.txt ADD, got {:?}",
            changes.iter().map(|c| &c.path).collect::<Vec<_>>(),
        );
    }))
    .await;
}

#[tokio::test]
async fn branch_point_of_other_is_two_way() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let main_rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("a.txt", b"base".as_slice())],
        )
        .await;
        let feature = create_branch(
            &repository_context,
            "feature",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let feature_rev = push_revision(
            &repository_context,
            feature,
            main_rev,
            1,
            &[
                ("a.txt", b"base".as_slice()),
                ("feature.txt", b"hi".as_slice()),
            ],
        )
        .await;

        // Diff main_rev (which is feature's branch point) against
        // feature_rev. Same-branch logic doesn't apply (different
        // branches), but main_rev appears in feature.stack so this
        // is the "branch-point-of-other" 2-way path.
        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(main_rev.into()),
                QueryTo::SignatureTo(feature_rev.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header, got {other:?}"),
        };
        // No base because this collapses to 2-way mode.
        assert!(header.identifier_base.is_none());
        assert!(header.signature_base.is_none());
        // No conflicts in 2-way mode.
        assert!(
            items[1..]
                .iter()
                .all(|item| !matches!(item.payload, Some(Payload::Conflict(_))))
        );
    }))
    .await;
}

#[tokio::test]
async fn three_way_diff_populates_base_and_emits_conflict() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let main_rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("conflict.txt", b"base".as_slice())],
        )
        .await;
        // Two sibling branches that both modify conflict.txt
        // differently — the 3-way merge must report a conflict.
        let branch_a = create_branch(
            &repository_context,
            "branch_a",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let a_rev = push_revision(
            &repository_context,
            branch_a,
            main_rev,
            1,
            &[("conflict.txt", b"changed-by-a".as_slice())],
        )
        .await;
        let branch_b = create_branch(
            &repository_context,
            "branch_b",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let b_rev = push_revision(
            &repository_context,
            branch_b,
            main_rev,
            1,
            &[("conflict.txt", b"changed-by-b".as_slice())],
        )
        .await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(a_rev.into()),
                QueryTo::SignatureTo(b_rev.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header, got {other:?}"),
        };
        // 3-way: base populated.
        let base_id = header
            .identifier_base
            .as_ref()
            .expect("identifier_base set");
        assert_eq!(BranchId::from(&base_id.branch_id), main);
        let base_sig = header.signature_base.as_ref().expect("signature_base set");
        assert_eq!(Hash::from(base_sig.as_ref()), main_rev);
        // At least one conflict reported.
        assert!(
            items[1..]
                .iter()
                .any(|item| matches!(item.payload, Some(Payload::Conflict(_)))),
            "expected at least one conflict",
        );
    }))
    .await;
}

/// Two branches whose recorded branch points share no revision have no base that both histories
/// hold, so the diff is refused. The stream carries the status, since the base is resolved once
/// the response has started.
#[tokio::test]
async fn three_way_diff_of_histories_that_share_no_revision_is_refused() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let main_rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("file.txt", b"main".as_slice())],
        )
        .await;
        // A second root on a branch of its own, so main's history holds none of its revisions.
        let other = create_branch(&repository_context, "other", vec![]).await;
        let other_rev = push_revision(
            &repository_context,
            other,
            Hash::default(),
            1,
            &[("file.txt", b"other".as_slice())],
        )
        .await;
        let branch_a = create_branch(
            &repository_context,
            "branch_a",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let a_rev = push_revision(
            &repository_context,
            branch_a,
            main_rev,
            2,
            &[("file.txt", b"changed-by-a".as_slice())],
        )
        .await;
        let branch_b = create_branch(
            &repository_context,
            "branch_b",
            vec![BranchPoint {
                branch: main,
                revision: other_rev,
            }],
        )
        .await;
        let b_rev = push_revision(
            &repository_context,
            branch_b,
            other_rev,
            2,
            &[("file.txt", b"changed-by-b".as_slice())],
        )
        .await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(a_rev.into()),
                QueryTo::SignatureTo(b_rev.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let status = collect(response)
            .await
            .into_iter()
            .find_map(Result::err)
            .expect("the stream must end in a status");
        assert_eq!(
            status.code(),
            tonic::Code::FailedPrecondition,
            "got {status:?}"
        );
    }))
    .await;
}

#[tokio::test]
async fn three_way_autoresolve_streams_a_cleanly_merging_conflict_as_an_automerged_change() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let main_rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("merged.txt", b"one\ntwo\nthree\nfour\nfive\n".as_slice())],
        )
        .await;
        let mut tips = Vec::new();
        for (name, content) in [
            ("branch_a", b"ONE\ntwo\nthree\nfour\nfive\n".as_slice()),
            ("branch_b", b"one\ntwo\nthree\nfour\nFIVE\n".as_slice()),
        ] {
            let branch = create_branch(
                &repository_context,
                name,
                vec![BranchPoint {
                    branch: main,
                    revision: main_rev,
                }],
            )
            .await;
            tips.push(
                push_revision(
                    &repository_context,
                    branch,
                    main_rev,
                    1,
                    &[("merged.txt", content)],
                )
                .await,
            );
        }

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(tips[0].into()),
                QueryTo::SignatureTo(tips[1].into()),
                true,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        assert!(
            items
                .iter()
                .all(|item| !matches!(item.payload, Some(Payload::Conflict(_)))),
            "expected the conflict to be resolved: {items:?}",
        );
        let changes: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.payload {
                Some(Payload::Change(change)) => Some(change),
                _ => None,
            })
            .collect();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].path, "merged.txt");
        assert!(changes[0].automerged, "{:?}", changes[0]);
    }))
    .await;
}

#[tokio::test]
async fn unknown_signature_returns_not_found() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let bogus = Hash::from(random::<[u8; 32]>());
        let real = {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&repository_context, "main", vec![]).await;
            push_revision(&repository_context, main, Hash::default(), 1, &[]).await
        };
        let err = match handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(bogus.into()),
                QueryTo::SignatureTo(real.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        {
            Ok(_) => panic!("unknown signature must fail"),
            Err(err) => err,
        };
        assert_eq!(err.code(), tonic::Code::NotFound);
    }))
    .await;
}

#[tokio::test]
async fn zero_from_signature_diffs_as_two_way_showing_all_adds() {
    // State::deserialize returns an empty state for the zero hash,
    // so every file in rev1 appears as an ADD in the diff.
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let rev1 = {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&repository_context, "main", vec![]).await;
            push_revision(
                &repository_context,
                main,
                Hash::default(),
                1,
                &[("a.txt", b"hello".as_slice())],
            )
            .await
        };

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(Hash::default().into()),
                QueryTo::SignatureTo(rev1.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();

        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header first, got {other:?}"),
        };
        assert_eq!(Hash::from(header.signature_from.as_ref()), Hash::default());
        assert_eq!(Hash::from(header.signature_to.as_ref()), rev1);
        assert!(header.identifier_base.is_none(), "2-way: no base");

        let changes: Vec<&thin_client_v1::DiffChange> = items[1..]
            .iter()
            .filter_map(|item| match &item.payload {
                Some(Payload::Change(c)) => Some(c),
                _ => None,
            })
            .collect();
        assert!(
            changes
                .iter()
                .any(|c| c.path == "a.txt" && c.action == thin_client_v1::Action::Add as i32),
            "expected a.txt ADD, got {changes:?}",
        );
    }))
    .await;
}

#[tokio::test]
async fn zero_to_signature_diffs_as_two_way_showing_all_adds() {
    // State::deserialize returns an empty state for the zero hash,
    // so every file in rev1 appears as an DELETE in the diff.
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let rev1 = {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&repository_context, "main", vec![]).await;
            push_revision(
                &repository_context,
                main,
                Hash::default(),
                1,
                &[("a.txt", b"hello".as_slice())],
            )
            .await
        };

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(rev1.into()),
                QueryTo::SignatureTo(Hash::default().into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();

        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header first, got {other:?}"),
        };
        assert_eq!(Hash::from(header.signature_from.as_ref()), rev1);
        assert_eq!(Hash::from(header.signature_to.as_ref()), Hash::default());
        assert!(header.identifier_base.is_none(), "2-way: no base");

        let changes: Vec<&thin_client_v1::DiffChange> = items[1..]
            .iter()
            .filter_map(|item| match &item.payload {
                Some(Payload::Change(c)) => Some(c),
                _ => None,
            })
            .collect();
        assert!(
            changes
                .iter()
                .any(|c| c.path == "a.txt" && c.action == thin_client_v1::Action::Delete as i32),
            "expected a.txt DELETE, got {changes:?}",
        );
    }))
    .await;
}

#[tokio::test]
async fn unset_query_to_returns_invalid_argument() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let mut request = Request::new(RevisionDiffRequest {
            query_from: Some(QueryFrom::SignatureFrom(Hash::default().into())),
            query_to: None,
            autoresolve: false,
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        let err = match handler(
            request,
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        {
            Ok(_) => panic!("missing query_to must fail"),
            Err(err) => err,
        };
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }))
    .await;
}

#[tokio::test]
async fn identifier_query_resolves_through_diff() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let main = create_branch(&repository_context, "main", vec![]).await;
        let rev1 = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("a.txt", b"v1".as_slice())],
        )
        .await;
        let rev2 = push_revision(
            &repository_context,
            main,
            rev1,
            2,
            &[("a.txt", b"v1".as_slice()), ("b.txt", b"new".as_slice())],
        )
        .await;

        // Query by identifier on both sides: (main, 1) vs (main, 0) — the
        // latter resolves to latest (rev2). Same-branch 2-way diff.
        let response = handler(
            make_request(
                repository,
                QueryFrom::IdentifierFrom(model_v1::RevisionIdentifier {
                    branch_id: main.into(),
                    number: 1,
                }),
                QueryTo::IdentifierTo(model_v1::RevisionIdentifier {
                    branch_id: main.into(),
                    number: 0,
                }),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header, got {other:?}"),
        };
        assert_eq!(Hash::from(header.signature_from.as_ref()), rev1);
        assert_eq!(Hash::from(header.signature_to.as_ref()), rev2);
        assert_eq!(header.identifier_from.as_ref().unwrap().number, 1);
        assert_eq!(header.identifier_to.as_ref().unwrap().number, 2);
        assert!(header.identifier_base.is_none());
    }))
    .await;
}

#[tokio::test]
async fn three_way_clean_merge_has_base_but_no_conflicts() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        // Common ancestor on main; two sibling branches change
        // disjoint files (no overlap → no conflict).
        let main = create_branch(&repository_context, "main", vec![]).await;
        let main_rev = push_revision(
            &repository_context,
            main,
            Hash::default(),
            1,
            &[("shared.txt", b"base".as_slice())],
        )
        .await;
        let branch_a = create_branch(
            &repository_context,
            "branch_a",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let a_rev = push_revision(
            &repository_context,
            branch_a,
            main_rev,
            1,
            &[
                ("shared.txt", b"base".as_slice()),
                ("only_a.txt", b"a-content".as_slice()),
            ],
        )
        .await;
        let branch_b = create_branch(
            &repository_context,
            "branch_b",
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let b_rev = push_revision(
            &repository_context,
            branch_b,
            main_rev,
            1,
            &[
                ("shared.txt", b"base".as_slice()),
                ("only_b.txt", b"b-content".as_slice()),
            ],
        )
        .await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(a_rev.into()),
                QueryTo::SignatureTo(b_rev.into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let items: Vec<_> = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"))
            .collect();
        let header = match &items[0].payload {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header, got {other:?}"),
        };
        // 3-way: base populated.
        assert!(header.identifier_base.is_some());
        assert!(header.signature_base.is_some());
        // No conflicts: the two branches touched disjoint files.
        assert!(
            items[1..]
                .iter()
                .all(|item| !matches!(item.payload, Some(Payload::Conflict(_)))),
            "expected zero conflicts for disjoint changes",
        );
    }))
    .await;
}

/// Builds main with a change after branch B's branch point, then merges B
/// back into main. Returns B's tip and the merge revision, so B's tip is an
/// ancestor of the merge only through the merge's second parent (UCS-25014).
async fn push_branch_merged_into_main(repository: &Arc<RepositoryContext>) -> (Hash, Hash) {
    let main = create_branch(repository, "main", vec![]).await;
    let main_rev1 = push_revision(
        repository,
        main,
        Hash::default(),
        1,
        &[("shared.txt", b"base".as_slice())],
    )
    .await;
    let branch_b = create_branch(
        repository,
        "branch_b",
        vec![BranchPoint {
            branch: main,
            revision: main_rev1,
        }],
    )
    .await;
    let b_rev = push_revision(
        repository,
        branch_b,
        main_rev1,
        1,
        &[
            ("shared.txt", b"base".as_slice()),
            ("only_b.txt", b"b-content".as_slice()),
        ],
    )
    .await;
    let main_rev2 = push_revision(
        repository,
        main,
        main_rev1,
        2,
        &[
            ("shared.txt", b"base".as_slice()),
            ("only_main.txt", b"main-content".as_slice()),
        ],
    )
    .await;
    let merge_rev = push_merge_revision(
        repository,
        main,
        main_rev2,
        b_rev,
        3,
        &[
            ("shared.txt", b"base".as_slice()),
            ("only_b.txt", b"b-content".as_slice()),
            ("only_main.txt", b"main-content".as_slice()),
        ],
    )
    .await;
    (b_rev, merge_rev)
}

/// Runs `RevisionDiff(from, to)` over the merge history and returns the
/// header and each change as `(path, action)`.
async fn diff_over_merge_history(
    from: fn(Hash, Hash) -> Hash,
    to: fn(Hash, Hash) -> Hash,
) -> (thin_client_v1::RevisionDiffHeader, Vec<(String, i32)>) {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        let (b_rev, merge_rev) = push_branch_merged_into_main(&repository_context).await;

        let response = handler(
            make_request(
                repository,
                QueryFrom::SignatureFrom(from(b_rev, merge_rev).into()),
                QueryTo::SignatureTo(to(b_rev, merge_rev).into()),
                false,
            ),
            immutable_store,
            mutable_store,
            allow_all(),
            RevisionDiffConfig::default(),
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
        )
        .await
        .expect("handler ok");

        let mut items = collect(response)
            .await
            .into_iter()
            .map(|r| r.expect("stream item"));
        let header = match items.next().and_then(|item| item.payload) {
            Some(Payload::Header(h)) => h,
            other => panic!("expected header first, got {other:?}"),
        };
        let changes = items
            .filter_map(|item| match item.payload {
                Some(Payload::Change(c)) => Some((c.path, c.action)),
                Some(Payload::Conflict(c)) => panic!("unexpected conflict {c:?}"),
                _ => None,
            })
            .collect();
        (header, changes)
    }))
    .await
}

#[tokio::test]
async fn from_merged_into_to_diffs_two_way() {
    let (header, changes) =
        diff_over_merge_history(|b_rev, _merge| b_rev, |_b_rev, merge| merge).await;

    assert!(header.signature_base.is_none(), "expected 2-way");
    assert_eq!(
        changes,
        vec![(
            "only_main.txt".to_string(),
            thin_client_v1::Action::Add as i32
        )],
    );
}

#[tokio::test]
async fn to_merged_into_from_diffs_two_way() {
    let (header, changes) =
        diff_over_merge_history(|_b_rev, merge| merge, |b_rev, _merge| b_rev).await;

    assert!(header.signature_base.is_none(), "expected 2-way");
    assert_eq!(
        changes,
        vec![(
            "only_main.txt".to_string(),
            thin_client_v1::Action::Delete as i32
        )],
    );
}

fn make_partition_id() -> RepositoryId {
    RepositoryId::from(uuid::Uuid::now_v7())
}

/// Drain whatever is already queued on the receiver, returning the
/// payloads in arrival order. Used to inspect what `PartitionTable`
/// announced on the wire.
async fn drain_now(rx: &mut mpsc::Receiver<Result<RevisionDiffResponse, Status>>) -> Vec<Payload> {
    let mut out = Vec::new();
    while let Ok(Some(Ok(RevisionDiffResponse { payload: Some(p) }))) =
        tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await
    {
        out.push(p);
    }
    out
}

#[tokio::test]
async fn partition_table_parent_id_returns_zero_no_announcement() {
    let parent = make_partition_id();
    let (tx, mut rx) = mpsc::channel::<Result<RevisionDiffResponse, Status>>(8);
    let mut table = PartitionTable::new(parent);

    let index = table
        .resolve_or_announce(parent, &tx)
        .await
        .expect("parent partition must resolve");
    assert_eq!(index, 0);

    let drained = drain_now(&mut rx).await;
    assert!(
        drained.is_empty(),
        "parent partition must not be announced, got {drained:?}",
    );
}

#[tokio::test]
async fn partition_table_first_link_emits_partition_then_returns_one() {
    let parent = make_partition_id();
    let linked = make_partition_id();
    let (tx, mut rx) = mpsc::channel::<Result<RevisionDiffResponse, Status>>(8);
    let mut table = PartitionTable::new(parent);

    let index = table
        .resolve_or_announce(linked, &tx)
        .await
        .expect("linked partition resolves");
    assert_eq!(index, 1);

    let drained = drain_now(&mut rx).await;
    assert_eq!(drained.len(), 1, "exactly one partition announcement");
    let Payload::Partition(p) = &drained[0] else {
        panic!("expected Partition payload, got {drained:?}");
    };
    assert_eq!(p.index, 1);
    assert_eq!(RepositoryId::from(p.link_partition.as_ref()), linked);
}

#[tokio::test]
async fn partition_table_repeated_lookup_does_not_reannounce() {
    let parent = make_partition_id();
    let linked = make_partition_id();
    let (tx, mut rx) = mpsc::channel::<Result<RevisionDiffResponse, Status>>(8);
    let mut table = PartitionTable::new(parent);

    let first = table.resolve_or_announce(linked, &tx).await.unwrap();
    let _ = drain_now(&mut rx).await;
    let second = table.resolve_or_announce(linked, &tx).await.unwrap();
    let drained = drain_now(&mut rx).await;
    assert_eq!(first, second);
    assert!(
        drained.is_empty(),
        "repeated lookup must not announce again, got {drained:?}",
    );
}

#[tokio::test]
async fn partition_table_two_distinct_ids_get_one_and_two_in_order() {
    let parent = make_partition_id();
    let a = make_partition_id();
    let b = make_partition_id();
    let (tx, mut rx) = mpsc::channel::<Result<RevisionDiffResponse, Status>>(8);
    let mut table = PartitionTable::new(parent);

    assert_eq!(table.resolve_or_announce(a, &tx).await.unwrap(), 1);
    assert_eq!(table.resolve_or_announce(b, &tx).await.unwrap(), 2);
    assert_eq!(
        table.resolve_or_announce(a, &tx).await.unwrap(),
        1,
        "lookup of A after B reuses index 1",
    );

    let drained = drain_now(&mut rx).await;
    assert_eq!(drained.len(), 2, "only two announcements total");
    let Payload::Partition(p1) = &drained[0] else {
        panic!("first must be Partition, got {drained:?}");
    };
    let Payload::Partition(p2) = &drained[1] else {
        panic!("second must be Partition, got {drained:?}");
    };
    assert_eq!(p1.index, 1);
    assert_eq!(RepositoryId::from(p1.link_partition.as_ref()), a);
    assert_eq!(p2.index, 2);
    assert_eq!(RepositoryId::from(p2.link_partition.as_ref()), b);
}

#[tokio::test]
async fn partition_table_receiver_dropped_propagates() {
    let parent = make_partition_id();
    let linked = make_partition_id();
    let (tx, rx) = mpsc::channel::<Result<RevisionDiffResponse, Status>>(8);
    let mut table = PartitionTable::new(parent);

    drop(rx);
    let outcome = table.resolve_or_announce(linked, &tx).await;
    assert!(
        matches!(outcome, Err(SendOutcome::ReceiverDropped)),
        "got {outcome:?}",
    );
}

/// Serializes a revision of a linked repository holding `sub/a.txt`, and
/// returns it with the node of `sub`. Revisions with the same `contents` mount
/// the same tree under different signatures.
async fn write_linked_revision(
    linked: &Arc<RepositoryContext>,
    revision_number: u64,
    contents: &[u8],
) -> (Hash, NodeID) {
    let state = state::State::new();
    state.set_revision_number(revision_number);
    let address = lore_revision::immutable::write(
        linked.clone(),
        lore_storage::Context::default(),
        bytes::Bytes::copy_from_slice(contents),
        lore_storage::WriteOptions::default(),
    )
    .await
    .expect("immutable::write");
    let directory = Node {
        name_hash: hash_string("sub"),
        ..Default::default()
    };
    let sub = state
        .node_add(linked.clone(), ROOT_NODE, directory, "sub")
        .await
        .expect("add directory node");
    let node = Node {
        flags: NodeFlags::File.bits(),
        name_hash: hash_string("a.txt"),
        address,
        ..Default::default()
    };
    state
        .node_add(linked.clone(), sub, node, "a.txt")
        .await
        .expect("node_add");
    let revision = state
        .serialize(linked.clone(), &get_write_token())
        .await
        .expect("serialize linked state");
    (revision, sub)
}

/// Pushes main with a link into `linked` at `pins[0]`, as its name, pin and
/// mount source,
/// then sibling branches A and B off it with the link at `pins[1]` and
/// `pins[2]`, `None` meaning no link. A and B also each edit a file of their
/// own. Returns main's, A's and B's revision.
async fn push_link_pins(
    repository: &Arc<RepositoryContext>,
    linked: RepositoryId,
    pins: [Option<(&'static str, Hash, NodeID)>; 3],
) -> [Hash; 3] {
    let link = |pin: Option<(&'static str, Hash, NodeID)>| {
        pin.map(|(name, pin, mount_source)| (name, linked, pin, mount_source))
    };
    let main = create_branch(repository, "main", vec![]).await;
    let base = push_linked_revision(
        repository,
        main,
        [Hash::default(); 2],
        1,
        &[],
        link(pins[0]),
    )
    .await;
    let stack = vec![BranchPoint {
        branch: main,
        revision: base,
    }];
    let branch_a = create_branch(repository, "branch_a", stack.clone()).await;
    let a = push_linked_revision(
        repository,
        branch_a,
        [base, Hash::default()],
        1,
        &[("a.txt", b"a".as_slice())],
        link(pins[1]),
    )
    .await;
    let branch_b = create_branch(repository, "branch_b", stack).await;
    let b = push_linked_revision(
        repository,
        branch_b,
        [base, Hash::default()],
        1,
        &[("b.txt", b"b".as_slice())],
        link(pins[2]),
    )
    .await;
    [base, a, b]
}

/// Runs `RevisionDiff(from, to)` for a caller `authorizer` admits and returns
/// the repositories the stream announces as partitions.
async fn announced_partitions(
    repository: RepositoryId,
    stores: (Arc<dyn ImmutableStore>, Arc<dyn MutableStore>),
    authorizer: Arc<dyn RepositoryAuthorizer>,
    from: Hash,
    to: Hash,
) -> Vec<RepositoryId> {
    let response = handler(
        make_request(
            repository,
            QueryFrom::SignatureFrom(from.into()),
            QueryTo::SignatureTo(to.into()),
            false,
        ),
        stores.0,
        stores.1,
        authorizer,
        RevisionDiffConfig::default(),
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
    )
    .await
    .expect("handler ok");
    collect(response)
        .await
        .into_iter()
        .filter_map(|item| match item.expect("stream item").payload {
            Some(Payload::Partition(partition)) => {
                Some(RepositoryId::from(partition.link_partition.as_ref()))
            }
            _ => None,
        })
        .collect()
}

/// Every diff that touches a link announces the link's repository, whether or
/// not the caller may read it, so a stream without a partition is the same
/// for every caller.
#[tokio::test]
async fn touched_link_is_announced_to_every_caller() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let linked_id = random::<RepositoryId>();
        let linked = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            linked_id,
            allow_all_repositories(),
        ));
        let (pin, sub) = write_linked_revision(&linked, 1, b"v1").await;
        let (same_content, _) = write_linked_revision(&linked, 2, b"v1").await;
        let (new_content, _) = write_linked_revision(&linked, 3, b"v2").await;

        // `pins` per `push_link_pins`, and the diffs to run over its revisions.
        let at = |pin| Some(("dir/linked", pin, ROOT_NODE));
        let cases = [
            (
                "source re-pins to the same content",
                [at(pin), at(same_content), at(pin)],
                &[(1, 2), (0, 1)][..],
            ),
            (
                "source re-pins to new content",
                [at(pin), at(new_content), at(pin)],
                &[(1, 2), (0, 1)],
            ),
            (
                "source renames the link's directory in case and re-pins to the same content",
                [
                    at(pin),
                    Some(("Dir/linked", same_content, ROOT_NODE)),
                    at(pin),
                ],
                &[(1, 2), (0, 1)],
            ),
            (
                "target re-pins to the same content",
                [at(pin), at(pin), at(same_content)],
                &[(1, 2), (0, 2)],
            ),
            (
                "target remounts the link at the same pin",
                [at(pin), at(pin), Some(("dir/linked", pin, sub))],
                &[(1, 2), (0, 2)],
            ),
            (
                "source adds the link",
                [None, at(pin), None],
                &[(1, 2), (0, 1)],
            ),
            (
                "source removes the link",
                [at(pin), None, at(pin)],
                &[(1, 2), (0, 1)],
            ),
        ];
        for (case, pins, diffs) in cases {
            let repository = random::<RepositoryId>();
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let revisions = push_link_pins(&repository_context, linked_id, pins).await;
            for &(from, to) in diffs {
                for (caller, authorizer) in [
                    ("reader", allow_all()),
                    (
                        "host-only",
                        Arc::new(HostOnlyAuthorizer) as Arc<dyn RepositoryAuthorizer>,
                    ),
                ] {
                    assert_eq!(
                        announced_partitions(
                            repository,
                            (immutable_store.clone(), mutable_store.clone()),
                            authorizer,
                            revisions[from],
                            revisions[to],
                        )
                        .await,
                        vec![linked_id],
                        "{case}: diff {from} -> {to} for the {caller} caller",
                    );
                }
            }
        }
    }))
    .await;
}

const MERGED_LINES: &str = "one\ntwo\nthree\nfour\nfive\n";

/// An edit a branch makes to a file's base content.
type Edit = fn(&str) -> String;

/// Converts `contents` to a file list for a push.
fn as_files(contents: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    contents
        .iter()
        .map(|(name, content)| (name.as_str(), content.as_slice()))
        .collect()
}

/// Pushes each of `files` on main, then pushes non-conflicting edits to each on two branches from
/// main. Returns main's revision, the two branch tips, and the hash of each file's base content.
/// Only the 3-way merge of a file reads its base content.
async fn auto_merging_branches(
    repository: &Arc<RepositoryContext>,
    files: &[&str],
) -> (Hash, [Hash; 2], Vec<Hash>) {
    let bases: Vec<String> = files
        .iter()
        .map(|name| format!("{name}\n{MERGED_LINES}"))
        .collect();
    let contents = |edit: Edit| -> Vec<(String, Vec<u8>)> {
        files
            .iter()
            .zip(&bases)
            .map(|(name, base)| (name.to_string(), edit(base).into_bytes()))
            .collect()
    };

    let main = create_branch(repository, "main", vec![]).await;
    let base_files = contents(str::to_string);
    let main_rev =
        push_revision(repository, main, Hash::default(), 1, &as_files(&base_files)).await;
    let mut tips = [Hash::default(); 2];
    let edits: [(&str, Edit); 2] = [
        ("branch_a", |base| base.replace("one", "ONE")),
        ("branch_b", |base| base.replace("five", "FIVE")),
    ];
    for (tip, (name, edit)) in tips.iter_mut().zip(edits) {
        let branch = create_branch(
            repository,
            name,
            vec![BranchPoint {
                branch: main,
                revision: main_rev,
            }],
        )
        .await;
        let edited = contents(edit);
        *tip = push_revision(repository, branch, main_rev, 1, &as_files(&edited)).await;
    }
    let mut base_contents = Vec::with_capacity(bases.len());
    for base in bases {
        let address = lore_revision::immutable::write(
            repository.clone(),
            lore_storage::Context::default(),
            bytes::Bytes::from(base),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("immutable::write");
        base_contents.push(address.hash);
    }
    (main_rev, tips, base_contents)
}

/// Waits until `gated` holds a read, failing rather than hanging if none arrives.
async fn wait_for_held_read(gated: &crate::store::test_support::GatedGetStore) {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        gated.wait_for_in_flight(|held| *held > 0),
    )
    .await
    .expect("the producer reaches the gated read");
}

/// Opens `gated` and asserts that the producer's held read resumes. An aborted producer is never
/// polled again, so its held read never resumes.
async fn assert_held_read_resumes(gated: &crate::store::test_support::GatedGetStore) {
    gated.open();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        gated.wait_for_released(|released| *released > 0),
    )
    .await
    .expect("the producer's held read resumes once the gate opens");
}

/// Reads `stream` up to its final status, the item a transport ends the response with, and asserts
/// that the stream stays open after it while `gated` holds the producer's read.
async fn until_status(
    stream: &mut RevisionDiffStream,
    gated: &crate::store::test_support::GatedGetStore,
) -> Vec<Result<RevisionDiffResponse, Status>> {
    let mut items = Vec::new();
    loop {
        let item = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
            .await
            .expect("the final status arrives while the producer's read is held")
            .expect("the stream carries a final status");
        let ended = item.is_err();
        items.push(item);
        if ended {
            break;
        }
    }
    assert!(gated.in_flight() > 0, "the producer's read is still held");
    assert!(
        futures::FutureExt::now_or_never(stream.next()).is_none(),
        "the stream stays open while the producer's read is held",
    );
    items
}

/// Opens `gated` and asserts that the stream then ends, once the handler has joined its producer.
async fn assert_ends_once_opened(
    stream: &mut RevisionDiffStream,
    gated: &crate::store::test_support::GatedGetStore,
) {
    gated.open();
    let next = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
        .await
        .expect("the stream ends once the producer's read resumes");
    assert!(
        next.is_none(),
        "nothing follows the final status, got {next:?}"
    );
}

mod cancelled_request {
    use lore_revision::runtime::Cancellation;
    use lore_server::util::core_hop::with_request_cancellation;

    use super::*;

    /// Runs the diff of `from` against `to` as a cancelled request, answering what the stream
    /// carried.
    async fn cancelled_diff(
        repository: RepositoryId,
        immutable_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        from: Hash,
        to: Hash,
    ) -> Vec<Result<RevisionDiffResponse, Status>> {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        with_request_cancellation(cancellation, async move {
            let response = handler(
                make_request(
                    repository,
                    QueryFrom::SignatureFrom(from.into()),
                    QueryTo::SignatureTo(to.into()),
                    false,
                ),
                immutable_store,
                mutable_store,
                allow_all(),
                RevisionDiffConfig::default(),
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
            )
            .await
            .expect("the revisions resolve before the diff starts");
            collect(response).await
        })
        .await
    }

    /// Asserts the stream ended in CANCELLED without carrying a change or conflict.
    fn assert_cancelled_without_changes(items: &[Result<RevisionDiffResponse, Status>]) {
        let (last, earlier) = items.split_last().expect("the stream carries an answer");
        let status = last.as_ref().expect_err("the stream ends in an error");
        assert_eq!(status.code(), tonic::Code::Cancelled, "{status:?}");
        for item in earlier {
            let item = item.as_ref().expect("only the last item is an error");
            assert!(
                matches!(item.payload, Some(Payload::Header(_))),
                "a cancelled diff carries no changes, got {item:?}",
            );
        }
    }

    /// A cancelled 2-way diff ends its stream in CANCELLED rather than diffing.
    #[tokio::test]
    async fn a_cancelled_two_way_diff_answers_cancelled() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("test stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&repository_context, "main", vec![]).await;
            let rev1 = push_revision(
                &repository_context,
                main,
                Hash::default(),
                1,
                &[("a.txt", b"v1".as_slice())],
            )
            .await;
            let rev2 = push_revision(
                &repository_context,
                main,
                rev1,
                2,
                &[("a.txt", b"v1".as_slice()), ("b.txt", b"new".as_slice())],
            )
            .await;

            let items =
                cancelled_diff(repository, immutable_store, mutable_store, rev1, rev2).await;
            assert_cancelled_without_changes(&items);
        }))
        .await;
    }

    /// A cancelled 3-way diff ends its stream in CANCELLED rather than diffing.
    #[tokio::test]
    async fn a_cancelled_three_way_diff_answers_cancelled() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("test stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&repository_context, "main", vec![]).await;
            let main_rev = push_revision(
                &repository_context,
                main,
                Hash::default(),
                1,
                &[("conflict.txt", b"base".as_slice())],
            )
            .await;
            let mut tips = Vec::new();
            for (name, content) in [("branch_a", b"by-a".as_slice()), ("branch_b", b"by-b")] {
                let branch_id = create_branch(
                    &repository_context,
                    name,
                    vec![BranchPoint {
                        branch: main,
                        revision: main_rev,
                    }],
                )
                .await;
                tips.push(
                    push_revision(
                        &repository_context,
                        branch_id,
                        main_rev,
                        1,
                        &[("conflict.txt", content)],
                    )
                    .await,
                );
            }

            let items =
                cancelled_diff(repository, immutable_store, mutable_store, tips[0], tips[1]).await;
            assert_cancelled_without_changes(&items);
        }))
        .await;
    }

    /// If a 3-way diff is cancelled while its producer waits at a point that doesn't accept
    /// cancellation, CANCELLED is sent without waiting for the producer. The producer's wait is
    /// left to finish rather than cut off, and the stream ends once the producer has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_three_way_diff_cancelled_while_producing_answers_cancelled_without_the_diff() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("test stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let (_, tips, base_contents) =
                auto_merging_branches(&repository_context, &["merged.txt"]).await;
            let gated =
                crate::store::test_support::GatedGetStore::new(immutable_store, base_contents);

            let cancellation = Cancellation::new();
            let response = with_request_cancellation(
                cancellation.clone(),
                handler(
                    make_request(
                        repository,
                        QueryFrom::SignatureFrom(tips[0].into()),
                        QueryTo::SignatureTo(tips[1].into()),
                        true,
                    ),
                    gated.clone(),
                    mutable_store,
                    allow_all(),
                    RevisionDiffConfig::default(),
                    DEFAULT_HISTORY_STEP_SIZE,
                    RevisionListAcceleration::default(),
                ),
            )
            .await
            .expect("the revisions resolve before the diff starts");

            wait_for_held_read(&gated).await;
            cancellation.cancel();
            let mut stream = response.into_inner();
            let items = until_status(&mut stream, &gated).await;
            assert_cancelled_without_changes(&items);
            assert_ends_once_opened(&mut stream, &gated).await;
        }))
        .await;
    }
}

mod header_lookup_failure {
    use lore_revision::runtime::Cancellation;
    use lore_server::util::core_hop::with_request_cancellation;

    use super::*;

    /// If a 3-way diff's header can't be built while its producer waits at a point that doesn't
    /// accept cancellation, the error is sent without waiting for the producer and the request is
    /// cancelled. The producer's wait is left to finish rather than cut off, and the stream ends
    /// once the producer has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_three_way_diff_whose_header_fails_answers_the_error_without_waiting_for_the_diff() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("test stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let (main_rev, tips, base_contents) =
                auto_merging_branches(&repository_context, &["merged.txt"]).await;
            // The header names the base revision through its metadata, which the producer doesn't
            // read.
            let base_metadata =
                lore_revision::state::State::deserialize(repository_context.clone(), main_rev)
                    .await
                    .expect("the base state loads")
                    .metadata_hash();
            let gated = crate::store::test_support::GatedGetStore::failing_after_held(
                immutable_store,
                base_contents,
                [base_metadata],
            );

            let cancellation = Cancellation::new();
            let response = with_request_cancellation(
                cancellation.clone(),
                handler(
                    make_request(
                        repository,
                        QueryFrom::SignatureFrom(tips[0].into()),
                        QueryTo::SignatureTo(tips[1].into()),
                        true,
                    ),
                    gated.clone(),
                    mutable_store,
                    allow_all(),
                    RevisionDiffConfig::default(),
                    DEFAULT_HISTORY_STEP_SIZE,
                    RevisionListAcceleration::default(),
                ),
            )
            .await
            .expect("the revisions resolve before the diff starts");

            wait_for_held_read(&gated).await;
            let mut stream = response.into_inner();
            let items = until_status(&mut stream, &gated).await;
            let [only] = items.as_slice() else {
                panic!("the stream carries only the error, got {items:?}");
            };
            let status = only.as_ref().expect_err("the stream ends in an error");
            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
            assert!(
                cancellation.is_cancelled(),
                "the request is cancelled so the producer stops",
            );
            assert_ends_once_opened(&mut stream, &gated).await;
        }))
        .await;
    }
}

mod client_stopped_reading {
    use super::*;

    /// If a 3-way diff's client stops reading while the producer still has work to do, the
    /// producer finishes its wait without interruption.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_three_way_diff_whose_client_stops_reading_leaves_the_producer_to_finish() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("test stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let (_, tips, base_contents) =
                auto_merging_branches(&repository_context, &["a.txt", "b.txt"]).await;
            // Whichever file the producer merges first is held until the client has gone, which
            // makes its item undeliverable. The merge after it is held so the producer still has a
            // read in flight once that item can't be sent.
            let second = crate::store::test_support::GatedGetStore::passing_first(
                immutable_store,
                base_contents.clone(),
                1,
            );
            let first =
                crate::store::test_support::GatedGetStore::new(second.clone(), base_contents);

            let response = handler(
                make_request(
                    repository,
                    QueryFrom::SignatureFrom(tips[0].into()),
                    QueryTo::SignatureTo(tips[1].into()),
                    true,
                ),
                first.clone(),
                mutable_store,
                allow_all(),
                RevisionDiffConfig::default(),
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
            )
            .await
            .expect("the revisions resolve before the diff starts");

            let mut stream = response.into_inner();
            let header = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
                .await
                .expect("the header arrives")
                .expect("the stream carries the header")
                .expect("the header is not an error");
            assert!(
                matches!(header.payload, Some(Payload::Header(_))),
                "the stream opens with the header, got {header:?}",
            );
            wait_for_held_read(&first).await;
            drop(stream);
            first.open();
            wait_for_held_read(&second).await;
            assert_held_read_resumes(&second).await;
        }))
        .await;
    }
}

/// Runs `RevisionDiff(from, to)` for a caller `authorizer` admits and returns
/// the changes it streams at `path`.
async fn changes_at(
    repository: RepositoryId,
    stores: (Arc<dyn ImmutableStore>, Arc<dyn MutableStore>),
    authorizer: Arc<dyn RepositoryAuthorizer>,
    (from, to): (Hash, Hash),
    path: &str,
) -> Vec<thin_client_v1::DiffChange> {
    let response = handler(
        make_request(
            repository,
            QueryFrom::SignatureFrom(from.into()),
            QueryTo::SignatureTo(to.into()),
            false,
        ),
        stores.0,
        stores.1,
        authorizer,
        RevisionDiffConfig::default(),
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
    )
    .await
    .expect("handler ok");
    collect(response)
        .await
        .into_iter()
        .filter_map(|item| match item.expect("stream item").payload {
            Some(Payload::Change(change)) if change.path == path => Some(change),
            _ => None,
        })
        .collect()
}

/// A link that changes on one branch is reported once at its mount, as a change of the link node
/// from the pin it left to the pin it took, the same to a caller who may read the linked
/// repository and to one who may not.
#[tokio::test]
async fn a_changed_link_is_reported_once_to_every_caller() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let linked_repository = |id| {
            Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                allow_all_repositories(),
            ))
        };
        let (linked_id, other_id) = (random::<RepositoryId>(), random::<RepositoryId>());
        let (pin, _) = write_linked_revision(&linked_repository(linked_id), 1, b"v1").await;
        let (new_pin, sub) = write_linked_revision(&linked_repository(linked_id), 2, b"v2").await;
        let (other_pin, _) = write_linked_revision(&linked_repository(other_id), 1, b"o1").await;

        let cases = [
            ("re-pinned", (linked_id, new_pin, ROOT_NODE)),
            ("re-pinned and remounted", (linked_id, new_pin, sub)),
            (
                "replaced by a link to another repository",
                (other_id, other_pin, ROOT_NODE),
            ),
        ];
        for (case, (to_repository, to_pin, mount_source)) in cases {
            let repository = random::<RepositoryId>();
            let repository_context = linked_repository(repository);
            let main = create_branch(&repository_context, "main", vec![]).await;
            let before = push_linked_revision(
                &repository_context,
                main,
                [Hash::default(); 2],
                1,
                &[],
                Some(("linked", linked_id, pin, ROOT_NODE)),
            )
            .await;
            let after = push_linked_revision(
                &repository_context,
                main,
                [before, Hash::default()],
                2,
                &[],
                Some(("linked", to_repository, to_pin, mount_source)),
            )
            .await;

            let mut reported = Vec::new();
            for authorizer in [
                allow_all(),
                Arc::new(HostOnlyAuthorizer) as Arc<dyn RepositoryAuthorizer>,
            ] {
                reported.push(
                    changes_at(
                        repository,
                        (immutable_store.clone(), mutable_store.clone()),
                        authorizer,
                        (before, after),
                        "linked",
                    )
                    .await,
                );
            }
            let address = |hash: Hash, repository: RepositoryId| model_v1::Address {
                hash: hash.into(),
                context: repository.into(),
            };
            let [reader, host_only] = reported.try_into().expect("two callers");
            let [change] = reader.as_slice() else {
                panic!("{case}: one change at the mount, got {reader:?}");
            };
            assert_eq!(
                (
                    change.node_type,
                    change.content_from.clone(),
                    change.content_to.clone()
                ),
                (
                    thin_client_v1::NodeType::Link as i32,
                    Some(address(pin, linked_id)),
                    Some(address(to_pin, to_repository)),
                ),
                "{case}",
            );
            assert_eq!(host_only, reader, "{case}: the same to every caller");
        }
    }))
    .await;
}

/// What a 3-way diff reports at a link's mount: the kind of item, then the pin each side of it
/// leaves, the source's change first.
type AtMount = (
    &'static str,
    Option<model_v1::Address>,
    Option<model_v1::Address>,
);

/// Runs the thin-client `RevisionDiff(from, to)` and the legacy `BranchDiff` of the same sides for
/// a caller `authorizer` admits, and returns what each reports at `path`.
async fn three_way_at(
    repository: RepositoryId,
    stores: (Arc<dyn ImmutableStore>, Arc<dyn MutableStore>),
    authorizer: Arc<dyn RepositoryAuthorizer>,
    (from, to): ((BranchId, Hash), (BranchId, Hash)),
    autoresolve: bool,
    path: &str,
) -> (Vec<AtMount>, Vec<AtMount>) {
    let response = handler(
        make_request(
            repository,
            QueryFrom::SignatureFrom(from.1.into()),
            QueryTo::SignatureTo(to.1.into()),
            autoresolve,
        ),
        stores.0.clone(),
        stores.1.clone(),
        authorizer.clone(),
        RevisionDiffConfig::default(),
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
    )
    .await
    .expect("handler ok");
    let thin = collect(response)
        .await
        .into_iter()
        .filter_map(|item| match item.expect("stream item").payload {
            Some(Payload::Change(change)) if change.path == path => {
                Some(("change", change.content_from, change.content_to))
            }
            Some(Payload::Conflict(conflict))
                if conflict
                    .change_from
                    .as_ref()
                    .is_some_and(|change| change.path == path) =>
            {
                let pin = |change: Option<thin_client_v1::DiffChange>| {
                    change.and_then(|change| change.content_to)
                };
                Some((
                    "conflict",
                    pin(conflict.change_from),
                    pin(conflict.change_to),
                ))
            }
            _ => None,
        })
        .collect();

    let mut request = Request::new(lore_proto::BranchDiffRequest {
        branch_target: to.0.into(),
        branch_source: from.0.into(),
        revision_target: Some(to.1.into()),
        revision_source: Some(from.1.into()),
        autoresolve,
    });
    request.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
    );
    let legacy =
        lore_server::grpc::handlers::branch_diff::handler(request, stores.0, stores.1, authorizer)
            .await
            .expect("branch diff")
            .into_inner();
    let address = |side: &Option<lore_proto::Path>| {
        side.as_ref().map(|side| {
            let address = lore_base::types::Address::from(side.address.clone());
            model_v1::Address {
                hash: address.hash.into(),
                context: address.context.into(),
            }
        })
    };
    let at_path = |diff: &lore_proto::PathDiff| {
        diff.to
            .as_ref()
            .or(diff.from.as_ref())
            .is_some_and(|side| side.path == path)
    };
    let legacy = legacy
        .diffs
        .iter()
        .filter(|diff| at_path(diff))
        .map(|diff| ("change", address(&diff.from), address(&diff.to)))
        .chain(
            legacy
                .conflicts
                .iter()
                .filter(|conflict| conflict.diff_base.as_ref().is_some_and(at_path))
                .map(|conflict| {
                    let pin = |diff: &Option<lore_proto::PathDiff>| {
                        diff.as_ref().and_then(|diff| address(&diff.to))
                    };
                    (
                        "conflict",
                        pin(&conflict.diff_base),
                        pin(&conflict.diff_compare),
                    )
                }),
        )
        .collect();
    (thin, legacy)
}

/// A 3-way diff reports a link either side changed once at its mount, as a change where the
/// source alone changed it, as a conflict where the two leave different links, and not at all
/// where the two leave it alike, the same to a caller who may read the linked repository and to
/// one who may not.
#[tokio::test]
async fn a_link_either_side_changed_is_reported_once_in_a_three_way_diff() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("test stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let linked_id = random::<RepositoryId>();
        let linked = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            linked_id,
            allow_all_repositories(),
        ));
        let (pin, _) = write_linked_revision(&linked, 1, b"v1").await;
        let (new_pin, sub) = write_linked_revision(&linked, 2, b"v2").await;
        let (other_pin, _) = write_linked_revision(&linked, 3, b"v3").await;
        let other_branch = BranchId::from(uuid::Uuid::now_v7());
        let address = |hash: Hash| {
            Some(model_v1::Address {
                hash: hash.into(),
                context: linked_id.into(),
            })
        };

        // The link each side leaves, as its pin, mount source and branch, what the diff reports at
        // the mount, and whether the legacy `BranchDiff`, which takes branch moves from the source
        // alone, reports the same.
        let cases = [
            (
                "the source re-pins",
                (new_pin, ROOT_NODE, BranchId::default()),
                (pin, ROOT_NODE, BranchId::default()),
                vec![("change", address(pin), address(new_pin))],
                true,
            ),
            (
                "the source moves only the branch",
                (pin, ROOT_NODE, other_branch),
                (pin, ROOT_NODE, BranchId::default()),
                vec![("change", address(pin), address(pin))],
                true,
            ),
            (
                "both move only the branch, alike",
                (pin, ROOT_NODE, other_branch),
                (pin, ROOT_NODE, other_branch),
                vec![],
                false,
            ),
            (
                "the source moves only the branch and the target re-pins",
                (pin, ROOT_NODE, other_branch),
                (new_pin, ROOT_NODE, BranchId::default()),
                vec![("conflict", address(pin), address(new_pin))],
                false,
            ),
            (
                "the source re-pins and the target moves only the branch",
                (new_pin, ROOT_NODE, BranchId::default()),
                (pin, ROOT_NODE, other_branch),
                vec![("conflict", address(new_pin), address(pin))],
                false,
            ),
            (
                "both re-pin to different pins",
                (new_pin, ROOT_NODE, BranchId::default()),
                (other_pin, ROOT_NODE, BranchId::default()),
                vec![("conflict", address(new_pin), address(other_pin))],
                true,
            ),
            (
                "both re-pin to one pin with different mounts",
                (new_pin, ROOT_NODE, BranchId::default()),
                (new_pin, sub, BranchId::default()),
                vec![("conflict", address(new_pin), address(new_pin))],
                true,
            ),
        ];
        for (
            case,
            (source_pin, source_mount, source_branch),
            (target_pin, target_mount, target_branch),
            expected,
            legacy_alike,
        ) in cases
        {
            let repository = random::<RepositoryId>();
            let context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let main = create_branch(&context, "main", vec![]).await;
            let base = push_linked_revision(
                &context,
                main,
                [Hash::default(); 2],
                1,
                &[],
                Some(("linked", linked_id, pin, ROOT_NODE)),
            )
            .await;
            let stack = vec![BranchPoint {
                branch: main,
                revision: base,
            }];
            let branch_a = create_branch(&context, "branch_a", stack.clone()).await;
            let source = push_linked_revision_reading(
                &context,
                branch_a,
                [base, Hash::default()],
                1,
                &[("a.txt", b"a".as_slice())],
                Some(("linked", linked_id, source_pin, source_mount)),
                source_branch,
            )
            .await;
            let branch_b = create_branch(&context, "branch_b", stack).await;
            let target = push_linked_revision_reading(
                &context,
                branch_b,
                [base, Hash::default()],
                1,
                &[("b.txt", b"b".as_slice())],
                Some(("linked", linked_id, target_pin, target_mount)),
                target_branch,
            )
            .await;

            for autoresolve in [false, true] {
                for (caller, authorizer) in [
                    ("reader", allow_all()),
                    (
                        "host-only",
                        Arc::new(HostOnlyAuthorizer) as Arc<dyn RepositoryAuthorizer>,
                    ),
                ] {
                    let (thin, legacy) = three_way_at(
                        repository,
                        (immutable_store.clone(), mutable_store.clone()),
                        authorizer,
                        ((branch_a, source), (branch_b, target)),
                        autoresolve,
                        "linked",
                    )
                    .await;
                    let context = format!("{case}, autoresolve {autoresolve}, {caller} caller");
                    assert_eq!(thin, expected, "RevisionDiff: {context}");
                    if legacy_alike {
                        assert_eq!(legacy, expected, "BranchDiff: {context}");
                    }
                }
            }
        }
    }))
    .await;
}
