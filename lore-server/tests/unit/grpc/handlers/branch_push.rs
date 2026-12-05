// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::branch;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::change::FileAction;
use lore_revision::commit::commit_in_memory_revision;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::state;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::util::request_tracker::CollectStep;
use lore_revision::util::request_tracker::StoreRequestTracker;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::branch_push::*;
use lore_server::grpc::server::RevisionListAcceleration;
use rand::random;
use tonic::Code;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpConnectInfo;

use crate::store::test_support::test_store_create;

async fn create_test_branch(repository: &Arc<RepositoryContext>) -> BranchId {
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let write_token = get_write_token();
    branch::create(
        repository.clone(),
        &write_token,
        branch_id,
        "test-branch",
        branch::default_category(),
        "creator",
        1,
        vec![],
        false,
        false,
    )
    .await
    .expect("create branch");
    branch_id
}

async fn serialize_revision(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent_self: Hash,
    parent_other: Hash,
    revision_number: u64,
) -> Arc<State> {
    let state = new_revision(
        repository,
        branch,
        parent_self,
        parent_other,
        revision_number,
    )
    .await;
    state
        .serialize(repository.clone(), &get_write_token())
        .await
        .expect("serialize state");
    state
}

/// An unserialized revision on `parent_self`, and on `parent_other` when it is not zero.
async fn new_revision(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent_self: Hash,
    parent_other: Hash,
    revision_number: u64,
) -> Arc<State> {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata.set_branch(branch).expect("set branch");
    let metadata_hash = metadata
        .serialize(repository.clone())
        .await
        .expect("serialize metadata");

    let state = State::new();
    state.set_parent_self(parent_self);
    if !parent_other.is_zero() {
        state.set_parent_other(parent_other);
    }
    state.set_revision_number(revision_number);
    state.set_metadata_hash(metadata_hash);
    state
}

/// A revision whose metadata names `payload`, so the walk collects an address
/// it never reads.
async fn serialize_revision_naming_a_payload(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    payload: Address,
) -> Arc<State> {
    let write_token = get_write_token();
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata.set_branch(branch).expect("set branch");
    metadata
        .set_address("build-artifact", payload)
        .expect("set the payload address");
    let metadata_hash = metadata
        .serialize(repository.clone())
        .await
        .expect("serialize metadata");

    let state = State::new();
    state.set_parent_self(Hash::default());
    state.set_revision_number(1);
    state.set_metadata_hash(metadata_hash);
    state
        .serialize(repository.clone(), &write_token)
        .await
        .expect("serialize state");
    state
}

/// A revision holding one file, so its state references node and name
/// fragments the walk has to read.
async fn serialize_revision_with_a_file(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Arc<State> {
    serialize_revision_adding_a_file(
        repository,
        branch,
        Hash::default(),
        Hash::default(),
        1,
        "file.txt",
    )
    .await
}

/// A revision on `parent_self`, and on `parent_other` when it is not zero, that adds the file
/// `name`.
async fn serialize_revision_adding_a_file(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent_self: Hash,
    parent_other: Hash,
    revision_number: u64,
    name: &str,
) -> Arc<State> {
    let state = new_revision(
        repository,
        branch,
        parent_self,
        parent_other,
        revision_number,
    )
    .await;
    state
        .node_add(
            repository.clone(),
            ROOT_NODE,
            Node {
                flags: NodeFlags::File.bits(),
                name_hash: lore_storage::hash::hash_string(name),
                ..Default::default()
            },
            name,
        )
        .await
        .expect("node_add");
    state
        .serialize(repository.clone(), &get_write_token())
        .await
        .expect("serialize state");
    state
}

/// A merge revision naming both parents and holding one file, so a walk against
/// either parent reaches the same node and name fragments.
async fn serialize_merge_with_a_file(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent_self: Hash,
    parent_other: Hash,
) -> Arc<State> {
    serialize_revision_adding_a_file(
        repository,
        branch,
        parent_self,
        parent_other,
        3,
        "merged.txt",
    )
    .await
}

/// Stages `node` as an add of `name` below `parent`.
async fn add_staged(
    repository: &Arc<RepositoryContext>,
    state: &State,
    parent: NodeID,
    node: Node,
    name: &str,
) -> NodeID {
    let node_id = state
        .node_add(repository.clone(), parent, node, name)
        .await
        .expect("add the node");
    state
        .node_mark(
            repository,
            node_id,
            Mark::staged_and_dirty(NodeFlags::StagedAdd, NodeFlags::DirtyAdd),
        )
        .await
        .expect("stage the add");
    node_id
}

/// A change a revision [`commit_files`] commits makes.
#[derive(Clone, Copy)]
enum Change {
    /// Adds a file holding its path, at most one directory deep, with its directory, which takes
    /// mode 0, the mode staging gives a directory. The file's identity derives from its path, so
    /// two revisions adding a file at one path add the same file.
    Add(&'static str),
    /// Deletes the file at the path.
    Delete(&'static str),
    /// Moves the file at the first path to the second, in a directory that exists.
    Move(&'static str, &'static str),
    /// Adds a file at the root whose content was never uploaded.
    AddUnuploaded(&'static str),
}

/// The node at `path` of `state`, which exists.
async fn node_at(repository: &Arc<RepositoryContext>, state: &State, path: &str) -> NodeID {
    state
        .find_node_link(repository.clone(), path)
        .await
        .expect("find the node")
        .node
}

/// Adds the file at `path` to `state`, as [`Change::Add`] describes.
async fn add_file(repository: &Arc<RepositoryContext>, state: &State, path: &str) {
    let mut parent = ROOT_NODE;
    let mut name = path;
    if let Some((directory, file)) = path.split_once('/') {
        name = file;
        parent = match state.find_node_link(repository.clone(), directory).await {
            Ok(link) if link.is_valid() => link.node,
            _ => {
                let node = Node {
                    name_hash: lore_storage::hash::hash_string(directory),
                    ..Default::default()
                };
                add_staged(repository, state, ROOT_NODE, node, directory).await
            }
        };
    }
    let file = Context::from(uuid::Uuid::from_u64_pair(
        lore_storage::hash::hash_string(path),
        0,
    ));
    let address = lore_revision::immutable::write(
        repository.clone(),
        file,
        bytes::Bytes::copy_from_slice(path.as_bytes()),
        lore_storage::WriteOptions::default(),
    )
    .await
    .expect("write the file content");
    let node = Node {
        flags: NodeFlags::File.bits(),
        mode: 0o644,
        size: path.len() as u64,
        address,
        name_hash: lore_storage::hash::hash_string(name),
        ..Default::default()
    };
    add_staged(repository, state, parent, node, name).await;
}

/// Commits on `branch` a revision on `parent`, or a first revision where it is zero, that makes
/// `changes`, and moves the branch's latest to it.
async fn commit_files(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    changes: &[Change],
) -> Hash {
    let state = if parent.is_zero() {
        State::new()
    } else {
        State::deserialize(repository.clone(), parent)
            .await
            .expect("load the parent")
    };
    for change in changes {
        match *change {
            Change::Add(path) => add_file(repository, &state, path).await,
            Change::AddUnuploaded(name) => {
                let node = Node {
                    flags: NodeFlags::File.bits(),
                    mode: 0o644,
                    size: 7,
                    address: Address::zero_context_hash(Hash::from([0xcd; 32])),
                    name_hash: lore_storage::hash::hash_string(name),
                    ..Default::default()
                };
                add_staged(repository, &state, ROOT_NODE, node, name).await;
            }
            Change::Delete(path) => {
                let node = node_at(repository, &state, path).await;
                state
                    .node_mark(
                        repository,
                        node,
                        Mark::staged_and_dirty(NodeFlags::StagedDelete, NodeFlags::DirtyDelete),
                    )
                    .await
                    .expect("delete the file");
            }
            Change::Move(from, to) => {
                let (directory, name) = to.rsplit_once('/').unwrap_or(("", to));
                let directory = node_at(repository, &state, directory).await;
                let node = node_at(repository, &state, from).await;
                let permit = state.moves_permit().await.expect("the moves permit");
                state
                    .node_move_staged(
                        repository.clone(),
                        node,
                        directory,
                        (name, lore_storage::hash::hash_string(name)),
                        &permit,
                        false,
                    )
                    .await
                    .expect("move the file");
            }
        }
    }
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata.set_branch(branch).expect("set branch");
    commit_in_memory_revision(
        repository.clone(),
        &get_write_token(),
        state,
        metadata,
        parent,
        Hash::default(),
        branch,
    )
    .await
    .expect("commit the revision")
}

/// [`commit_files`] leaving the latest of `branch` where it is: a revision a client committed on
/// `parent` and has yet to push.
async fn commit_unpushed(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    changes: &[Change],
) -> Hash {
    let latest = branch::load_latest(repository.clone(), branch)
        .await
        .expect("load the latest revision");
    try_store_latest(repository.clone(), branch, latest, parent)
        .await
        .expect("move the latest revision to the parent");
    let revision = commit_files(repository, branch, parent, changes).await;
    try_store_latest(repository.clone(), branch, revision, latest)
        .await
        .expect("move the latest revision back");
    revision
}

/// The path of every node of the revision `revision` below the root, each failing the test where
/// it carries a staged or a dirty flag.
async fn stored_paths(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> std::collections::BTreeSet<String> {
    let state = State::deserialize(repository.clone(), revision)
        .await
        .expect("load the revision");
    let mut paths = std::collections::BTreeSet::new();
    let mut pending = vec![(ROOT_NODE, String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        for child in state
            .node_children(repository.clone(), parent)
            .await
            .expect("list the children")
        {
            let node = state
                .node(repository.clone(), child)
                .await
                .expect("read a child");
            let name = state
                .node_name_clone(repository.clone(), child)
                .await
                .expect("read a name");
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            assert!(
                !node.is_staged() && !node.is_dirty(),
                "{path} is stored with flags {:#x}",
                node.flags
            );
            if node.is_directory() {
                pending.push((child, path.clone()));
            }
            paths.insert(path);
        }
    }
    paths
}

/// Copy the fragment at `hash` alone, leaving everything it references absent
/// in `target`.
async fn hand_over_fragment(
    source: &Arc<dyn lore_storage::ImmutableStore>,
    target: &Arc<dyn lore_storage::ImmutableStore>,
    repository: RepositoryId,
    hash: Hash,
) {
    let address = Address::zero_context_hash(hash);
    let data = source
        .clone()
        .get(repository, address)
        .await
        .expect("read the fragment to hand over");
    target
        .clone()
        .put(repository, address, data.fragment, data.payload, false)
        .await
        .expect("hand over the fragment");
}

/// Push revisions `numbers`, chained from `parent`. Returns the pushed
/// signatures oldest-first.
async fn push_linear_revisions(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    numbers: std::ops::RangeInclusive<u64>,
) -> Vec<Hash> {
    let mut parent = parent;
    let mut signatures = Vec::new();
    for number in numbers {
        let state = serialize_revision(repository, branch, parent, Hash::default(), number).await;
        parent = push(
            repository.clone(),
            None,
            branch,
            state.revision(),
            crate::util::test_support::PUSH_ANY,
            true,
            false,
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
            &mut PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            ),
        )
        .await
        .expect("push revision")
        .revision;
        signatures.push(parent);
    }
    signatures
}

/// Push a merge revision whose `parent_other` carries a much higher
/// revision number, so the branch's revision number jumps to
/// `other_revision_number + 1` and skips the numbers in between.
async fn push_jump_revision(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    other_revision_number: u64,
) -> (Hash, u64) {
    let other = serialize_revision(
        repository,
        branch,
        Hash::default(),
        Hash::default(),
        other_revision_number,
    )
    .await;
    let state = serialize_revision(
        repository,
        branch,
        parent,
        other.revision(),
        0, /* rewritten */
    )
    .await;

    let result = push(
        repository.clone(),
        None,
        branch,
        state.revision(),
        crate::util::test_support::PUSH_ANY,
        true,
        false,
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
        &mut PushReport::new(
            PushHandler::Legacy,
            Default::default(),
            lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        ),
    )
    .await
    .expect("push jump revision");
    (result.revision, result.revision_number)
}

/// The time `summary` counts across every phase.
fn phase_total(summary: &PushSummary) -> std::time::Duration {
    PushPhase::ALL
        .into_iter()
        .filter_map(|phase| summary.phase_duration(phase))
        .sum()
}

/// Read the revision sealed at `boundary`, or `None` when unsealed.
async fn load_step_key(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    boundary: u64,
) -> Option<Hash> {
    let (key, key_type) = branch::revision_step_key(
        repository::SALT_LORE,
        repository.id,
        branch,
        boundary,
        DEFAULT_HISTORY_STEP_SIZE,
    );
    repository
        .clone()
        .read_mutable_store()
        .load(repository.id, key, key_type)
        .await
        .ok()
        .filter(|revision| !revision.is_zero())
}

mod extract_client_ip {
    use super::*;

    #[test]
    fn use_x_forwarded_when_available() {
        let mut req = Request::new(());

        let xff_metadata_value: MetadataValue<_> = "10.0.0.1, 10.0.0.2".parse().unwrap();
        req.metadata_mut()
            .insert("x-forwarded-for", xff_metadata_value);

        // set remote address to make sure it's NOT used in presence of the XFF header
        let peer_addr = SocketAddr::from(([192, 168, 1, 42], 4242));
        req.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(peer_addr),
        });

        assert_eq!(
            extract_client_ip(&req),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
        );
    }

    #[test]
    fn dont_use_xff_when_it_contains_invalid_value() {
        let mut req = Request::new(());

        let xff_metadata_value: MetadataValue<_> = "10.0.0.lol, 10.0.0.wat".parse().unwrap();
        req.metadata_mut()
            .insert("x-forwarded-for", xff_metadata_value);

        let peer_addr = SocketAddr::from(([192, 168, 1, 42], 4242));
        req.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(peer_addr),
        });

        assert_eq!(
            extract_client_ip(&req),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)))
        );
    }

    #[test]
    fn still_uses_last_ip_when_xff_contains_invalid_value_in_chain() {
        let mut req = Request::new(());

        let xff_metadata_value: MetadataValue<_> =
            "10.0.0.lol, 10.0.0.wat, 10.0.0.42".parse().unwrap();
        req.metadata_mut()
            .insert("x-forwarded-for", xff_metadata_value);

        let peer_addr = SocketAddr::from(([192, 168, 1, 42], 4242));
        req.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(peer_addr),
        });

        assert_eq!(
            extract_client_ip(&req),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 42)))
        );
    }

    #[test]
    fn fallback_to_remote_addr() {
        let mut req = Request::new(());

        let peer_addr = SocketAddr::from(([192, 168, 1, 42], 31415));
        req.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(peer_addr),
        });

        assert_eq!(
            extract_client_ip(&req),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)))
        );
    }
}

mod push {
    use lore_revision::node::NodeFileMetadata;
    use lore_revision::node::NodeFileMetadataBlock;
    use lore_revision::node::node_to_file_metadata;
    use lore_revision::repository::prefetch::PrefetchCounts;
    use lore_revision::store::composite::CompositeStoreBuilder;
    use lore_storage::ImmutableStore;

    use super::*;

    #[tokio::test]
    async fn push_unknown_revision_returns_not_found() {
        let repository_id = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let write_token = get_write_token();
            branch::create(
                repository_context.clone(),
                &write_token,
                branch_id,
                "test-branch",
                branch::personal_category(),
                "test-creator",
                1,
                vec![],
                false,
                false,
            )
            .await
            .expect("Failed to create branch");

            // A hash with no corresponding state data in the immutable store
            let nonexistent_revision = random::<Hash>();

            let result = push(
                repository_context,
                None,
                branch_id,
                nonexistent_revision,
                crate::util::test_support::PUSH_ANY,
                true,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await;

            let Err(status) = result else {
                panic!("an unknown revision cannot be pushed");
            };
            assert_eq!(status.code(), Code::NotFound);
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_not_found(), "{error:?}");
        }))
        .await;
    }

    /// A fragment the walk cannot read is named as an address the caller
    /// reconstructs. Both detections share a code, so the message is what
    /// pins which one this reaches.
    #[tokio::test]
    async fn a_fragment_the_walk_cannot_read_names_its_address() {
        let repository_id = random::<RepositoryId>();

        let (peer_store, peer_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (store, mutable_store, _) = test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let peer = Arc::new(RepositoryContext::new_server_context(
                peer_store.clone(),
                peer_mutable,
                repository_id,
                allow_all_repositories(),
            ));
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;
            let state = serialize_revision_with_a_file(&peer, branch).await;

            hand_over_fragment(&peer_store, &store, repository_id, state.revision()).await;

            let Err(status) = push(
                repository,
                None,
                branch,
                state.revision(),
                crate::util::test_support::PUSH_ANY,
                true,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await
            else {
                panic!("a revision missing its fragments cannot be pushed");
            };

            assert_eq!(status.code(), Code::FailedPrecondition);
            assert!(
                status
                    .message()
                    .starts_with("Failed to collect new fragments"),
                "{}",
                status.message()
            );
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_address_not_found(), "{error:?}");
        }))
        .await;
    }

    /// A fragment the store answers as absent is named the same way, so the
    /// two paths that detect it report one condition.
    ///
    /// The revision and the blob holding its metadata are both handed over,
    /// since the walk reads both. What stays absent is the payload that
    /// metadata names, which the walk collects without reading, so the store
    /// query is what detects it.
    #[tokio::test]
    async fn a_fragment_the_store_reports_absent_names_its_address() {
        let repository_id = random::<RepositoryId>();

        let (peer_store, peer_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (store, mutable_store, _) = test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let peer = Arc::new(RepositoryContext::new_server_context(
                peer_store.clone(),
                peer_mutable,
                repository_id,
                allow_all_repositories(),
            ));
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;
            let payload = Address::zero_context_hash(Hash::from([0xabu8; 32]));
            let state = serialize_revision_naming_a_payload(&peer, branch, payload).await;
            hand_over_fragment(&peer_store, &store, repository_id, state.revision()).await;
            hand_over_fragment(&peer_store, &store, repository_id, state.metadata_hash()).await;

            let Err(status) = push(
                repository,
                None,
                branch,
                state.revision(),
                crate::util::test_support::PUSH_ANY,
                true,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await
            else {
                panic!("a revision missing a payload its metadata names cannot be pushed");
            };

            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                status.message(),
                format!("Missing fragment '{payload}'"),
                "the absent payload has to be the fragment named"
            );
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_address_not_found(), "{error:?}");
        }))
        .await;
    }

    /// A merge whose second parent the store cannot answer for is refused as the
    /// missing fragment it is.
    ///
    /// The merge and the blob holding its metadata are handed over, so what stays
    /// absent is the line the merge joins. That parent carries what the merge is
    /// verified against, so it is read rather than only queried, and the read has to
    /// report the address as a missing fragment like the query does.
    #[tokio::test]
    async fn a_merge_missing_its_other_parent_names_that_address() {
        let repository_id = random::<RepositoryId>();

        let (peer_store, peer_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (store, mutable_store, _) = test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let peer = Arc::new(RepositoryContext::new_server_context(
                peer_store.clone(),
                peer_mutable,
                repository_id,
                allow_all_repositories(),
            ));
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;
            let other =
                serialize_revision(&peer, branch, Hash::default(), Hash::default(), 1).await;
            let merge =
                serialize_revision(&peer, branch, Hash::default(), other.revision(), 2).await;

            hand_over_fragment(&peer_store, &store, repository_id, merge.revision()).await;
            hand_over_fragment(&peer_store, &store, repository_id, merge.metadata_hash()).await;

            let Err(status) = push(
                repository,
                None,
                branch,
                merge.revision(),
                crate::util::test_support::PUSH_ANY,
                true,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await
            else {
                panic!("a merge missing the line it joins cannot be pushed");
            };

            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                status.message(),
                format!(
                    "Missing fragment '{}'",
                    Address::zero_context_hash(other.revision())
                ),
                "the absent parent has to be the fragment named"
            );
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_address_not_found(), "{error:?}");
        }))
        .await;
    }

    /// A merge is verified against its second parent as well as its first, so a
    /// second parent the store cannot walk refuses the push.
    ///
    /// That parent and the blob holding its metadata are handed over, leaving the tree
    /// it names absent. The merge itself holds no file, so collecting it against its
    /// first parent reads nothing of that tree: what reaches it is the collection
    /// against the second parent, which is the one this covers.
    #[tokio::test]
    async fn a_merge_is_verified_against_the_tree_of_its_other_parent() {
        let repository_id = random::<RepositoryId>();

        let (peer_store, peer_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (store, mutable_store, _) = test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let peer = Arc::new(RepositoryContext::new_server_context(
                peer_store.clone(),
                peer_mutable,
                repository_id,
                allow_all_repositories(),
            ));
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;
            let other = serialize_revision_with_a_file(&peer, branch).await;
            let merge =
                serialize_revision(&peer, branch, Hash::default(), other.revision(), 2).await;

            for hash in [
                merge.revision(),
                merge.metadata_hash(),
                other.revision(),
                other.metadata_hash(),
            ] {
                hand_over_fragment(&peer_store, &store, repository_id, hash).await;
            }

            let Err(status) = push(
                repository,
                None,
                branch,
                merge.revision(),
                crate::util::test_support::PUSH_ANY,
                true,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await
            else {
                panic!("a merge whose other parent cannot be walked cannot be pushed");
            };

            assert_eq!(status.code(), Code::FailedPrecondition);
            assert!(
                status
                    .message()
                    .starts_with("Failed to collect new fragments"),
                "{}",
                status.message()
            );
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_address_not_found(), "{error:?}");
        }))
        .await;
    }

    #[tokio::test]
    async fn linear_history_seals_a_boundary_only_once_the_head_moves_past_it() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;

            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=100).await;

            // Revision 100 is the head, so segment 100 is still the open one.
            assert_eq!(load_step_key(&repository, branch, 100).await, None);

            push_linear_revisions(&repository, branch, chain[99], 101..=101).await;

            // Now the head has moved past 100, sealing it with revision 100.
            assert_eq!(
                load_step_key(&repository, branch, 100).await,
                Some(chain[99])
            );
            // Nothing above the head may be sealed.
            assert_eq!(load_step_key(&repository, branch, 200).await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn linear_history_seals_each_boundary_with_its_own_highest_revision() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;

            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=250).await;

            assert_eq!(
                load_step_key(&repository, branch, 100).await,
                Some(chain[99])
            );
            assert_eq!(
                load_step_key(&repository, branch, 200).await,
                Some(chain[199])
            );
            // Segment 300 holds the head at 250 and stays open.
            assert_eq!(load_step_key(&repository, branch, 300).await, None);
        }))
        .await;
    }

    /// A jump seals the boundaries between the two revisions and no
    /// others. The segment the new revision lands in stays open, since the
    /// revisions above it do not exist yet.
    #[tokio::test]
    async fn jump_seals_the_crossed_boundary_and_not_the_one_it_landed_in() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;

            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=99).await;
            let (_, revision_number) =
                push_jump_revision(&repository, branch, chain[98], 104).await;
            assert_eq!(revision_number, 105);

            // Boundary 100 is the only one crossed, answered by revision 99.
            assert_eq!(
                load_step_key(&repository, branch, 100).await,
                Some(chain[98])
            );
            // Segment 200 contains the new head at 105 and is still open.
            assert_eq!(load_step_key(&repository, branch, 200).await, None);
            assert_eq!(load_step_key(&repository, branch, 300).await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn jump_seals_every_boundary_it_skipped_over() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;

            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=150).await;
            assert_eq!(
                load_step_key(&repository, branch, 100).await,
                Some(chain[99])
            );

            let (_, revision_number) =
                push_jump_revision(&repository, branch, chain[149], 399).await;
            assert_eq!(revision_number, 400);

            // 150 -> 400 skips 200 and 300; both are answered by revision 150,
            // the highest revision numbered at or below them.
            assert_eq!(
                load_step_key(&repository, branch, 200).await,
                Some(chain[149])
            );
            assert_eq!(
                load_step_key(&repository, branch, 300).await,
                Some(chain[149])
            );
            // The boundary already sealed before the jump is left alone.
            assert_eq!(
                load_step_key(&repository, branch, 100).await,
                Some(chain[99])
            );
            // Segment 400 holds the new head, and 500 was never reached.
            assert_eq!(load_step_key(&repository, branch, 400).await, None);
            assert_eq!(load_step_key(&repository, branch, 500).await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn a_push_onto_the_head_stores_it_in_one_attempt_without_merging() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=1).await;
            let state = serialize_revision(&repository, branch, chain[0], Hash::default(), 2).await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository.clone(),
                None,
                branch,
                state.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("push onto the head");
            assert!(result.success);
            assert!(!result.fast_forward_merged);

            let summary = report.summary();
            assert_eq!(summary.store_latest_attempts, 1);
            assert_eq!(summary.fast_forward_merge_changes, None);
            assert_eq!(summary.phase, PushPhase::Commit);
            assert_eq!(summary.phase_duration(PushPhase::FastForwardMerge), None);
            assert!(summary.num_lookups > 0, "the fragments are verified");
            // The walk and the existence checks run inside the verify phase.
            let verify = summary
                .phase_duration(PushPhase::Verify)
                .expect("the push verifies");
            let collect = summary.verify_collect.expect("the walk is timed");
            let exist = summary
                .verify_exist
                .expect("the existence checks are timed");
            assert!(
                collect + exist <= verify,
                "{collect:?} + {exist:?} within {verify:?}"
            );
            let steps = summary
                .verify_collect_steps
                .expect("the walk's steps are timed");
            for step in CollectStep::ALL {
                let finished = steps
                    .finished(step)
                    .unwrap_or_else(|| panic!("{} finished in {steps}", step.label()));
                assert!(finished <= collect, "{} within the walk", step.label());
            }
            let commit = summary
                .phase_duration(PushPhase::Commit)
                .expect("the head is stored");
            assert!(commit > std::time::Duration::ZERO);
            assert_eq!(phase_total(&summary), summary.elapsed);
        }))
        .await;
    }

    /// The summary reports one metadata read for each node whose file metadata changes in the
    /// pushed revision. It also reports the peak number of metadata reads in flight: one, since all
    /// changed nodes are in one file metadata block.
    #[tokio::test]
    async fn a_push_reports_the_metadata_blobs_it_reads() {
        const CHANGED: u64 = 4;

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=1).await;

            let state = new_revision(&repository, branch, chain[0], Hash::default(), 2).await;
            let mut nodes = vec![];
            for index in 0..CHANGED {
                let name = format!("dir-{index}");
                let node = state
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        Node {
                            name_hash: lore_storage::hash::hash_string(&name),
                            ..Default::default()
                        },
                        &name,
                    )
                    .await
                    .expect("Failed to add a node");
                nodes.push(node);
            }
            let block_index = NodeFileMetadataBlock::index(node_to_file_metadata(nodes[0]));
            let metadata_block = state
                .block_file_metadata(repository.clone(), block_index)
                .await
                .expect("Failed to read the file metadata block");
            for (index, &node) in nodes.iter().enumerate() {
                let metadata_node = node_to_file_metadata(node);
                assert_eq!(
                    NodeFileMetadataBlock::index(metadata_node),
                    block_index,
                    "Every node must share one file metadata block"
                );
                let mut metadata = lore_revision::metadata::Metadata::new();
                metadata
                    .set_string("index", &index.to_string())
                    .expect("Failed to set the metadata value");
                let hash = metadata
                    .serialize(repository.clone())
                    .await
                    .expect("Failed to serialize the metadata");
                metadata_block
                    .write()
                    .node(NodeFileMetadata::index(metadata_node))
                    .metadata = hash;
            }
            metadata_block.write().mark_dirty();
            state.block_file_metadata_modified(metadata_block, block_index);
            state.mark_dirty();
            state
                .serialize(repository.clone(), &get_write_token())
                .await
                .expect("serialize state");

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository.clone(),
                None,
                branch,
                state.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("push with changed file metadata");
            assert!(result.success);

            let summary = report.summary();
            assert_eq!(summary.num_metadata_reads, CHANGED);
            assert_eq!(summary.peak_metadata_reads_in_flight, 1);
        }))
        .await;
    }

    #[tokio::test]
    async fn a_fast_forward_merge_reports_its_changes_and_the_swap_that_stored_it() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=2).await;

            // Rooted at revision 1 while the head is at 2, so the push has to merge the one
            // file it adds.
            let divergent = serialize_revision_adding_a_file(
                &repository,
                branch,
                chain[0],
                Hash::default(),
                2,
                "merged.txt",
            )
            .await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository.clone(),
                None,
                branch,
                divergent.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                true,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("fast-forward merge");
            assert!(result.fast_forward_merged);

            let summary = report.summary();
            assert_eq!(summary.store_latest_attempts, 1);
            assert_eq!(summary.fast_forward_merge_changes, Some(1));
            assert_eq!(summary.phase, PushPhase::Commit);
            let merge = summary
                .phase_duration(PushPhase::FastForwardMerge)
                .expect("the merge is timed");
            assert!(merge > std::time::Duration::ZERO);
            assert_eq!(phase_total(&summary), summary.elapsed);
        }))
        .await;
    }

    /// Stores a revision on `parent`, numbered `number`, whose metadata is the blob `metadata`
    /// names, answering its hash.
    async fn serialize_revision_with_metadata(
        repository: &Arc<RepositoryContext>,
        parent: Hash,
        number: u64,
        metadata: Hash,
    ) -> Hash {
        let state = State::new();
        state.set_parent_self(parent);
        state.set_revision_number(number);
        state.set_metadata_hash(metadata);
        state
            .serialize(repository.clone(), &get_write_token())
            .await
            .expect("serialize state");
        state.revision()
    }

    /// The latest revision of `branch`, which holds revisions 1 and 2, and the parent and number of
    /// a revision that a push stores onto the latest revision, or that a fast-forward merge
    /// merges, as `merging` says.
    async fn branch_to_push_to(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        merging: bool,
    ) -> (Hash, Hash, u64) {
        let chain = push_linear_revisions(repository, branch, Hash::default(), 1..=2).await;
        if merging {
            (chain[1], chain[0], 2)
        } else {
            (chain[1], chain[1], 3)
        }
    }

    /// A push whose revision's metadata holds a key twice, under a known type tag or one no build
    /// knows, is refused as an invalid argument and leaves the latest revision, whether the push
    /// stores the revision or merges it in a fast-forward merge.
    #[tokio::test]
    async fn a_revision_holding_a_key_twice_is_refused() {
        let string = lore_revision::metadata::MetadataType::String as u32;
        for (merging, tag) in [(false, string), (false, 99), (true, string), (true, 99)] {
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            Box::pin(LORE_CONTEXT.scope(execution, async move {
                let repository = Arc::new(RepositoryContext::new_server_context(
                    immutable_store,
                    mutable_store,
                    random::<RepositoryId>(),
                    allow_all_repositories(),
                ));
                let branch = create_test_branch(&repository).await;
                let (latest, parent, number) = branch_to_push_to(&repository, branch, merging).await;
                let mut metadata = lore_revision::metadata::Metadata::new();
                metadata.set_branch(branch).expect("set branch");
                metadata.set_string("custom", "a").expect("set the key");
                metadata.append_raw_entry(b"custom", b"b", tag);
                let metadata = metadata
                    .serialize(repository.clone())
                    .await
                    .expect("serialize metadata");
                let revision =
                    serialize_revision_with_metadata(&repository, parent, number, metadata).await;

                let refused = push(
                    repository.clone(),
                    None,
                    branch,
                    revision,
                    crate::util::test_support::PUSH_ANY,
                    false,
                    merging,
                    DEFAULT_HISTORY_STEP_SIZE,
                    RevisionListAcceleration::default(),
                    &mut PushReport::new(
                        PushHandler::Legacy,
                        Default::default(),
                        lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
                    ),
                )
                .await;
                assert_eq!(
                    refused.map(drop).map_err(|status| status.code()),
                    Err(Code::InvalidArgument),
                    "merging: {merging}, tag {tag}"
                );
                assert_eq!(
                    branch::load_latest_local(repository.clone(), branch)
                        .await
                        .expect("load the latest revision"),
                    latest,
                    "a refused push leaves the latest revision"
                );
            }))
            .await;
        }
    }

    /// A push whose revision names a metadata blob that isn't stored is refused by the fragment
    /// verification, which names the blob's address, whether the push stores the revision or
    /// merges it in a fast-forward merge.
    #[tokio::test]
    async fn a_revision_whose_metadata_is_not_stored_names_its_address() {
        for merging in [false, true] {
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            Box::pin(LORE_CONTEXT.scope(execution, async move {
                let repository = Arc::new(RepositoryContext::new_server_context(
                    immutable_store,
                    mutable_store,
                    random::<RepositoryId>(),
                    allow_all_repositories(),
                ));
                let branch = create_test_branch(&repository).await;
                let (latest, parent, number) = branch_to_push_to(&repository, branch, merging).await;
                let revision =
                    serialize_revision_with_metadata(&repository, parent, number, random::<Hash>())
                        .await;

                let Err(status) = push(
                    repository.clone(),
                    None,
                    branch,
                    revision,
                    crate::util::test_support::PUSH_ANY,
                    false,
                    merging,
                    DEFAULT_HISTORY_STEP_SIZE,
                    RevisionListAcceleration::default(),
                    &mut PushReport::new(
                        PushHandler::Legacy,
                        Default::default(),
                        lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
                    ),
                )
                .await
                else {
                    panic!("a revision whose metadata isn't stored cannot be pushed");
                };
                assert_eq!(status.code(), Code::FailedPrecondition, "merging: {merging}");
                let error = lore_transport::ProtocolError::from(status);
                assert!(error.is_address_not_found(), "merging: {merging}: {error:?}");
                assert_eq!(
                    branch::load_latest_local(repository.clone(), branch)
                        .await
                        .expect("load the latest revision"),
                    latest,
                    "a refused push leaves the latest revision"
                );
            }))
            .await;
        }
    }

    /// Pushes `revision` to `branch`, merging it on the server where the branch moved past its
    /// parent.
    async fn push_merging(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
    ) -> PushResult {
        push(
            repository.clone(),
            None,
            branch,
            revision,
            crate::util::test_support::PUSH_ANY,
            false,
            true,
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
            &mut PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            ),
        )
        .await
        .expect("push with a fast-forward merge")
    }

    /// A fast-forward merge stores the tree a commit of the pushed changes on the latest revision
    /// stores: no node staged, the deleted file gone, and every directory hashed over what it holds.
    #[tokio::test]
    async fn a_fast_forward_merge_stores_the_tree_a_commit_stores() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("dir/a.txt"), Change::Add("dir/b.txt")],
            )
            .await;
            let latest = commit_files(&repository, branch, base, &[Change::Add("other.txt")]).await;
            let pushed = [Change::Add("dir/c.txt"), Change::Delete("dir/b.txt")];
            let incoming = commit_unpushed(&repository, branch, base, &pushed).await;
            let expected = commit_unpushed(&repository, branch, latest, &pushed).await;

            let result = push_merging(&repository, branch, incoming).await;
            assert!(result.fast_forward_merged);

            assert_eq!(
                stored_paths(&repository, result.revision).await,
                stored_paths(&repository, expected).await
            );
            let mut roots = Vec::new();
            for revision in [result.revision, expected] {
                let state = State::deserialize(repository.clone(), revision)
                    .await
                    .expect("load the revision");
                roots.push(
                    state
                        .tree(repository.clone())
                        .await
                        .expect("read the tree")
                        .hash_root,
                );
            }
            assert_eq!(roots[0], roots[1]);
        }))
        .await;
    }

    /// The path, action and flags of each entry of the delta of `revision`, each failing the test
    /// where it names a node the revision does not hold at its path. A deleted node is left out.
    async fn delta_paths(
        repository: &Arc<RepositoryContext>,
        revision: Hash,
    ) -> Vec<(String, u16, u16)> {
        let state = State::deserialize(repository.clone(), revision)
            .await
            .expect("load the revision");
        let delta = state
            .delta_block(repository.clone())
            .await
            .expect("read the delta")
            .to_aligned::<NodeDelta>();
        let mut entries = Vec::new();
        for entry in delta.as_type_slice::<NodeDelta>() {
            if entry.action == FileAction::Delete as u16 {
                continue;
            }
            let path = state
                .node_path(repository.clone(), entry.node)
                .await
                .expect("read a delta path");
            assert_eq!(
                node_at(repository, &state, path.as_str()).await,
                entry.node,
                "the delta names {} at {path}",
                entry.node
            );
            entries.push((path.clone(), entry.action, entry.flags));
        }
        entries
    }

    /// The revisions the first-parent and the second-parent history of the file at `path` name in
    /// `revision`.
    async fn history_of(
        repository: &Arc<RepositoryContext>,
        revision: Hash,
        path: &str,
    ) -> [Hash; 2] {
        let state = State::deserialize(repository.clone(), revision)
            .await
            .expect("load the revision");
        let metadata_node = node_to_file_metadata(node_at(repository, &state, path).await);
        let block = state
            .block_file_metadata(
                repository.clone(),
                NodeFileMetadataBlock::index(metadata_node),
            )
            .await
            .expect("read the file metadata");
        block
            .read()
            .node(NodeFileMetadata::index(metadata_node))
            .revision
    }

    /// A fast-forward merge commits the merge as `lore branch merge` commits it: the moved file
    /// keeps its node, the delta is the merge's own, naming the nodes the merge revision holds and
    /// recording the move, the add and the add both sides make alike as merged, and the file
    /// history names the latest revision for the file it added and the pushed revision for the file
    /// the push added.
    #[tokio::test]
    async fn a_fast_forward_merge_records_its_own_delta_and_the_history_of_both_lines() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                lore_revision::state::allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("dir/a.txt"), Change::Add("other.txt")],
            )
            .await;
            let latest = commit_files(
                &repository,
                branch,
                base,
                &[Change::Add("dir/l.txt"), Change::Add("same.txt")],
            )
            .await;
            let incoming = commit_unpushed(
                &repository,
                branch,
                base,
                &[
                    Change::Move("dir/a.txt", "dir/z.txt"),
                    Change::Add("dir/p.txt"),
                    Change::Add("same.txt"),
                ],
            )
            .await;

            let result = push_merging(&repository, branch, incoming).await;
            assert!(result.fast_forward_merged);
            let merged = result.revision;

            let latest_state = State::deserialize(repository.clone(), latest)
                .await
                .expect("load the latest revision");
            let merged_state = State::deserialize(repository.clone(), merged)
                .await
                .expect("load the merged revision");
            assert_eq!(
                node_at(&repository, &merged_state, "dir/z.txt").await,
                node_at(&repository, &latest_state, "dir/a.txt").await
            );

            let merge = lore_revision::change::Flags::Merge.bits();
            let delta = delta_paths(&repository, merged).await;
            for (path, action) in [
                ("dir/z.txt", Some(FileAction::Move)),
                ("dir/p.txt", Some(FileAction::Add)),
                ("same.txt", None),
            ] {
                assert!(
                    delta.iter().any(|(at, recorded, flags)| at == path
                        && action.is_none_or(|action| *recorded == action as u16)
                        && flags & merge != 0),
                    "{path} in {delta:?}"
                );
            }
            assert!(
                !delta.iter().any(|(at, _, _)| at == "dir/l.txt"),
                "{delta:?}"
            );

            assert_eq!(
                history_of(&repository, merged, "dir/l.txt").await[0],
                latest
            );
            assert_eq!(
                history_of(&repository, merged, "dir/p.txt").await[1],
                incoming
            );
        }))
        .await;
    }

    /// A push moving a file that a fast-forward merge at the latest revision deleted is declined:
    /// the merge revision's parents and branch reach the 3-way diff as a client's would.
    #[tokio::test]
    async fn a_push_moving_a_file_a_merge_at_latest_deleted_is_declined() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("dir/a.txt"), Change::Add("other.txt")],
            )
            .await;
            let deleting =
                commit_unpushed(&repository, branch, base, &[Change::Delete("dir/a.txt")]).await;
            commit_files(&repository, branch, base, &[Change::Add("more.txt")]).await;
            assert!(
                push_merging(&repository, branch, deleting)
                    .await
                    .fast_forward_merged
            );
            let moving = commit_unpushed(
                &repository,
                branch,
                base,
                &[Change::Move("dir/a.txt", "dir/z.txt")],
            )
            .await;

            assert!(!push_merging(&repository, branch, moving).await.success);
        }))
        .await;
    }

    /// A branch force-pushed behind its recorded branch point is merged from where the histories
    /// meet. Merging from the branch point would drop the changes between the two.
    #[tokio::test]
    async fn a_fast_forward_merge_push_lacking_its_branch_point_keeps_the_latests_changes() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            let feature = branch::create(
                repository.clone(),
                &get_write_token(),
                BranchId::from(uuid::Uuid::now_v7()),
                "feature",
                branch::personal_category(),
                "creator",
                1,
                vec![lore_base::types::BranchPoint {
                    branch: main,
                    revision: r2,
                }],
                false,
                false,
            )
            .await
            .expect("Failed to create the feature branch");
            // A server merge, so the base is searched for through merges.
            let other = commit_unpushed(&repository, main, r1, &[Change::Add("c.txt")]).await;
            assert!(
                push_merging(&repository, main, other)
                    .await
                    .fast_forward_merged
            );
            let r3 = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            let rewound = commit_unpushed(&repository, feature, r1, &[Change::Add("f.txt")]).await;

            assert!(
                push_merging(&repository, main, rewound)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            let merged = State::deserialize(repository.clone(), latest)
                .await
                .expect("the latest must read back");
            assert_eq!((merged.parent_self(), merged.parent_other()), (r3, rewound));
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt", "c.txt", "f.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
            );
        }))
        .await;
    }

    /// Merged from where the histories meet, so no revision's changes are lost.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_several_revisions_onto_a_moved_latest_keeps_them_all() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            let r3 = commit_files(&repository, main, r2, &[Change::Add("c.txt")]).await;
            let first = commit_unpushed(&repository, main, r1, &[Change::Add("first.txt")]).await;
            let second =
                commit_unpushed(&repository, main, first, &[Change::Add("second.txt")]).await;

            assert!(
                push_merging(&repository, main, second)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            let merged = State::deserialize(repository.clone(), latest)
                .await
                .expect("the latest must read back");
            assert_eq!((merged.parent_self(), merged.parent_other()), (r3, second));
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt", "c.txt", "first.txt", "second.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
            );
        }))
        .await;
    }

    /// A retry of a merged push is merged from the revision itself, so a file the latest removed
    /// since stays removed.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_revision_merged_before_keeps_a_later_removal() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            let pushed = commit_unpushed(&repository, main, r1, &[Change::Add("p.txt")]).await;
            assert!(
                push_merging(&repository, main, pushed)
                    .await
                    .fast_forward_merged
            );
            let merged = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_ne!(merged, r2);
            commit_files(&repository, main, merged, &[Change::Delete("p.txt")]).await;

            push_merging(&repository, main, pushed).await;
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt"].map(String::from).into_iter().collect(),
            );
        }))
        .await;
    }

    /// As above, where the server stored the revision as it is.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_revision_stored_before_keeps_a_later_removal() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let pushed = commit_files(&repository, main, r1, &[Change::Add("p.txt")]).await;
            let removed = commit_files(&repository, main, pushed, &[Change::Delete("p.txt")]).await;
            commit_files(&repository, main, removed, &[Change::Add("b.txt")]).await;

            push_merging(&repository, main, pushed).await;
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt"].map(String::from).into_iter().collect(),
            );
        }))
        .await;
    }

    /// The latest merged the same two revisions, then removed a file of the first. The file stays
    /// removed, though the second is numbered higher.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_merge_made_twice_is_merged_from_its_first_parent() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            let first = commit_unpushed(&repository, main, r1, &[Change::Add("first.txt")]).await;
            let second =
                commit_unpushed(&repository, main, first, &[Change::Add("second.txt")]).await;
            assert!(
                push_merging(&repository, main, second)
                    .await
                    .fast_forward_merged
            );
            let merged = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            let removed = commit_files(&repository, main, merged, &[Change::Delete("b.txt")]).await;

            try_store_latest(repository.clone(), main, removed, r2)
                .await
                .expect("move the latest revision to the merge's first parent");
            let state = State::deserialize(repository.clone(), merged)
                .await
                .expect("load the tree of the merge");
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata.set_branch(main).expect("set branch");
            let again = commit_in_memory_revision(
                repository.clone(),
                &get_write_token(),
                state,
                metadata,
                r2,
                second,
                main,
            )
            .await
            .expect("commit the merge again");
            assert_ne!(again, merged);
            try_store_latest(repository.clone(), main, again, removed)
                .await
                .expect("move the latest revision back");

            assert!(
                push_merging(&repository, main, again)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "first.txt", "second.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
            );
        }))
        .await;
    }

    /// The latest lacks the merge's first parent, so it is merged from its second.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_merge_keeps_its_first_parents_changes() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            let first = commit_unpushed(&repository, main, r1, &[Change::Add("first.txt")]).await;
            assert!(
                push_merging(&repository, main, first)
                    .await
                    .fast_forward_merged
            );
            let merged = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            // The tree of a merge of `first` and r2, on a branch that never merged `first`
            try_store_latest(repository.clone(), main, merged, first)
                .await
                .expect("move the latest revision to the merge's first parent");
            let state = State::deserialize(repository.clone(), merged)
                .await
                .expect("load the tree of the merge");
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata.set_branch(main).expect("set branch");
            let pushed = commit_in_memory_revision(
                repository.clone(),
                &get_write_token(),
                state,
                metadata,
                first,
                r2,
                main,
            )
            .await
            .expect("commit the merge");
            try_store_latest(repository.clone(), main, pushed, r2)
                .await
                .expect("move the latest revision back");
            commit_files(&repository, main, r2, &[Change::Add("c.txt")]).await;

            assert!(
                push_merging(&repository, main, pushed)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt", "c.txt", "first.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
            );
        }))
        .await;
    }

    /// A merge made twice, as above, of two revisions that share no history.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_merge_of_unrelated_history_is_merged_from_its_first_parent()
     {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let first = commit_unpushed(
                &repository,
                main,
                Hash::default(),
                &[Change::Add("first.txt")],
            )
            .await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("b.txt")]).await;
            assert!(
                push_merging(&repository, main, first)
                    .await
                    .fast_forward_merged
            );
            let merged = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            let removed =
                commit_files(&repository, main, merged, &[Change::Delete("first.txt")]).await;

            try_store_latest(repository.clone(), main, removed, first)
                .await
                .expect("move the latest revision to the merge's first parent");
            let state = State::deserialize(repository.clone(), merged)
                .await
                .expect("load the tree of the merge");
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata.set_branch(main).expect("set branch");
            let pushed = commit_in_memory_revision(
                repository.clone(),
                &get_write_token(),
                state,
                metadata,
                first,
                r2,
                main,
            )
            .await
            .expect("commit the merge");
            try_store_latest(repository.clone(), main, pushed, removed)
                .await
                .expect("move the latest revision back");

            assert!(
                push_merging(&repository, main, pushed)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "b.txt"].map(String::from).into_iter().collect(),
            );
        }))
        .await;
    }

    /// A first revision has no history to lose, so it is merged from the empty tree.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_first_revision_keeps_both() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let pushed =
                commit_unpushed(&repository, main, Hash::default(), &[Change::Add("o.txt")]).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            assert_ne!(r1, pushed);

            assert!(
                push_merging(&repository, main, pushed)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "o.txt"].map(String::from).into_iter().collect(),
            );

            // Pushed again, it is in the latest's history, so the removal stands.
            commit_files(&repository, main, latest, &[Change::Delete("o.txt")]).await;
            push_merging(&repository, main, pushed).await;
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt"].map(String::from).into_iter().collect(),
            );
        }))
        .await;
    }

    /// Pushes a revision two ahead, and moves the latest as the push is about to store it: to the
    /// revision between where `to_first`, else to its sibling. Gives the latest's paths, and
    /// whether the server merged.
    async fn pushed_two_ahead_while_the_latest_moves(
        to_first: bool,
    ) -> (std::collections::BTreeSet<String>, bool) {
        use lore_server::test_util::PushStep;
        use lore_server::test_util::step_push;

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let first = commit_unpushed(&repository, main, r1, &[Change::Add("first.txt")]).await;
            let second =
                commit_unpushed(&repository, main, first, &[Change::Add("second.txt")]).await;
            let moved = if to_first {
                first
            } else {
                commit_unpushed(&repository, main, r1, &[Change::Add("b.txt")]).await
            };

            let (reached_tx, mut reached) = tokio::sync::mpsc::unbounded_channel();
            let resume = Arc::new(tokio::sync::Notify::new());
            let pushing = step_push(
                reached_tx,
                resume.clone(),
                push_merging(&repository, main, second),
            );
            let moving = async {
                assert_eq!(reached.recv().await, Some(PushStep::StoringLatest));
                try_store_latest(repository.clone(), main, r1, moved)
                    .await
                    .expect("move the latest revision");
                resume.notify_one();
                // Don't hold the push at a later step.
                while reached.recv().await.is_some() {
                    resume.notify_one();
                }
            };
            let (result, ()) = tokio::join!(pushing, moving);
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            (
                stored_paths(&repository, latest).await,
                result.fast_forward_merged,
            )
        }))
        .await
    }

    /// Decided again, and merged from where the histories meet.
    #[tokio::test]
    async fn a_fast_forward_merge_push_losing_the_swap_is_merged_with_all_its_revisions() {
        assert_eq!(
            pushed_two_ahead_while_the_latest_moves(false).await,
            (
                ["a.txt", "b.txt", "first.txt", "second.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
                true
            ),
        );
    }

    /// Decided again, and stored as it is.
    #[tokio::test]
    async fn a_fast_forward_merge_push_losing_the_swap_to_its_own_history_is_stored() {
        assert_eq!(
            pushed_two_ahead_while_the_latest_moves(true).await,
            (
                ["a.txt", "first.txt", "second.txt"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
                false
            ),
        );
    }

    /// A merge numbered too low to stop the walk of the latest's line is still not merged from its
    /// first parent, which would bring back a file the latest removed.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_merge_numbered_low_keeps_a_later_removal() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let r1 =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let r2 = commit_files(&repository, main, r1, &[Change::Add("f.txt")]).await;
            let side = commit_unpushed(&repository, main, r2, &[Change::Add("x.txt")]).await;
            let removed = commit_files(&repository, main, r2, &[Change::Delete("f.txt")]).await;
            try_store_latest(repository.clone(), main, removed, r1)
                .await
                .expect("move the latest revision to the merge's first parent");
            let state = State::deserialize(repository.clone(), side)
                .await
                .expect("load the other side");
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata.set_branch(main).expect("set branch");
            let merge = commit_in_memory_revision(
                repository.clone(),
                &get_write_token(),
                state,
                metadata,
                r1,
                side,
                main,
            )
            .await
            .expect("commit the merge");
            try_store_latest(repository.clone(), main, merge, removed)
                .await
                .expect("move the latest revision back");
            let low = State::deserialize(repository.clone(), merge)
                .await
                .expect("load the merge");
            low.set_revision_number(2);
            let low = low
                .serialize(repository.clone(), &get_write_token())
                .await
                .expect("store the merge numbered low");

            assert!(
                push_merging(&repository, main, low)
                    .await
                    .fast_forward_merged
            );
            let latest = branch::load_latest(repository.clone(), main)
                .await
                .expect("the branch tip must read back");
            assert_eq!(
                stored_paths(&repository, latest).await,
                ["a.txt", "x.txt"].map(String::from).into_iter().collect(),
            );
        }))
        .await;
    }

    /// Checks a push of a revision on one whose file was never uploaded is refused, onto a latest
    /// that is that one's parent or, where `moved`, has moved on.
    async fn refuses_a_revision_on_one_never_uploaded(moved: bool) {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            let mut latest =
                commit_files(&repository, main, Hash::default(), &[Change::Add("a.txt")]).await;
            let between = commit_unpushed(
                &repository,
                main,
                latest,
                &[Change::AddUnuploaded("gone.txt")],
            )
            .await;
            let tip = commit_unpushed(&repository, main, between, &[Change::Add("t.txt")]).await;
            if moved {
                latest = commit_files(&repository, main, latest, &[Change::Add("b.txt")]).await;
            }

            let Err(status) = push(
                repository.clone(),
                None,
                main,
                tip,
                crate::util::test_support::PUSH_ANY,
                false,
                true,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut PushReport::new(PushHandler::Legacy, Default::default(), lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT),
            )
            .await
            else {
                panic!("a revision on one missing its fragments cannot be pushed");
            };
            assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
            assert_eq!(
                branch::load_latest(repository.clone(), main)
                    .await
                    .expect("the branch tip must read back"),
                latest,
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn a_fast_forward_merge_push_storing_a_revision_never_uploaded_is_refused() {
        refuses_a_revision_on_one_never_uploaded(false).await;
    }

    #[tokio::test]
    async fn a_fast_forward_merge_push_merging_a_revision_never_uploaded_is_refused() {
        refuses_a_revision_on_one_never_uploaded(true).await;
    }

    #[tokio::test]
    async fn a_push_onto_a_moved_head_without_a_merge_is_declined() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=2).await;
            let stale = serialize_revision_adding_a_file(
                &repository,
                branch,
                chain[0],
                Hash::default(),
                2,
                "stale.txt",
            )
            .await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository.clone(),
                None,
                branch,
                stale.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("a declined push is answered, not failed");
            assert!(!result.success);
            assert_eq!(result.revision, chain[1]);

            report.finish();
            assert_eq!(report.summary().outcome, PushOutcome::Declined);
        }))
        .await;
    }

    /// A context for `repository` over a composite of an empty local tier in front of `holding`,
    /// and that local tier.
    async fn behind_an_empty_local_tier(
        holding: Arc<dyn ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
        repository: RepositoryId,
    ) -> (Arc<RepositoryContext>, Arc<dyn ImmutableStore>) {
        let local = lore_storage::local::immutable_store::create(
            None::<&str>,
            lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
            false,
            lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
        )
        .await
        .expect("local tier");
        let composite: Arc<dyn ImmutableStore> = Arc::new(
            CompositeStoreBuilder::default()
                .with_durable("holding".to_string(), holding)
                .expect("durable tier")
                .with_local("local".to_string(), local.clone())
                .expect("local tier")
                .build()
                .expect("composite store"),
        );
        let context = Arc::new(RepositoryContext::new_server_context(
            composite,
            mutable,
            repository,
            allow_all_repositories(),
        ));
        (context, local)
    }

    /// A push given a local tier starts a prefetch beside its verification's walk, and none for a
    /// merge when it merges nothing. What the prefetch fetches is not asserted: the walk can end
    /// first and drop it at any point.
    #[tokio::test]
    async fn a_push_prefetches_beside_its_verification() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let id = random::<RepositoryId>();
            let holding = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&holding).await;
            let chain = push_linear_revisions(&holding, branch, Hash::default(), 1..=1).await;
            let state = serialize_revision_adding_a_file(
                &holding,
                branch,
                chain[0],
                Hash::default(),
                2,
                "file.txt",
            )
            .await;
            let (repository, local) =
                behind_an_empty_local_tier(immutable_store, mutable_store, id).await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository,
                Some(&local),
                branch,
                state.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                false,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("push onto the head");
            assert!(result.success);

            let summary = report.summary();
            assert_eq!(
                summary.verify_prefetch.runs, 1,
                "{}",
                summary.verify_prefetch
            );
            assert_eq!(summary.merge_prefetch, PrefetchCounts::default());
        }))
        .await;
    }

    /// A push given no local tier runs no prefetch, though its store is a composite.
    #[tokio::test]
    async fn a_push_given_no_local_tier_prefetches_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let id = random::<RepositoryId>();
            let holding = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&holding).await;
            let chain = push_linear_revisions(&holding, branch, Hash::default(), 1..=2).await;
            let divergent = serialize_revision_adding_a_file(
                &holding,
                branch,
                chain[0],
                Hash::default(),
                2,
                "merged.txt",
            )
            .await;
            let (repository, _local) =
                behind_an_empty_local_tier(immutable_store, mutable_store, id).await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository,
                None,
                branch,
                divergent.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                true,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("fast-forward merge");
            assert!(result.fast_forward_merged);

            let summary = report.summary();
            assert_eq!(
                (summary.verify_prefetch, summary.merge_prefetch),
                (PrefetchCounts::default(), PrefetchCounts::default())
            );
        }))
        .await;
    }

    /// A fast-forward merge given a local tier starts a prefetch beside its diff. What the prefetch
    /// fetches is not asserted: the diff can end first and drop it at any point.
    #[tokio::test]
    async fn a_fast_forward_merge_prefetches_beside_its_diff() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let id = random::<RepositoryId>();
            let holding = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&holding).await;
            let chain = push_linear_revisions(&holding, branch, Hash::default(), 1..=2).await;
            // Rooted at revision 1 while the head is at 2, so the push has to merge.
            let divergent = serialize_revision_adding_a_file(
                &holding,
                branch,
                chain[0],
                Hash::default(),
                2,
                "merged.txt",
            )
            .await;
            let (repository, local) =
                behind_an_empty_local_tier(immutable_store, mutable_store, id).await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = push(
                repository,
                Some(&local),
                branch,
                divergent.revision(),
                crate::util::test_support::PUSH_ANY,
                false,
                true,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                &mut report,
            )
            .await
            .expect("fast-forward merge");
            assert!(result.fast_forward_merged);

            let summary = report.summary();
            assert_eq!(summary.merge_prefetch.runs, 1, "{}", summary.merge_prefetch);
        }))
        .await;
    }
}

mod cancelled_push {
    use lore_revision::runtime::Cancellation;
    use lore_server::test_util::PushStep;
    use lore_server::test_util::step_push;
    use lore_server::util::core_hop::with_request_cancellation;
    use lore_server::util::setup_execution;

    use super::*;

    #[tokio::test]
    async fn a_cancelled_push_answers_cancelled_and_leaves_the_head() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                lore_revision::state::allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=1).await;
            let state = serialize_revision(&repository, branch, chain[0], Hash::default(), 2).await;

            let cancellation = Cancellation::new();
            cancellation.cancel();
            let cancelled = with_request_cancellation(cancellation, async {
                setup_execution("test", String::default(), String::default())
            })
            .await;

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let result = LORE_CONTEXT
                .scope(
                    cancelled,
                    push(
                        repository.clone(),
                        None,
                        branch,
                        state.revision(),
                        crate::util::test_support::PUSH_ANY,
                        false,
                        false,
                        DEFAULT_HISTORY_STEP_SIZE,
                        RevisionListAcceleration::default(),
                        &mut report,
                    ),
                )
                .await;
            let Err(status) = result else {
                panic!("a cancelled push stops before it moves the head");
            };
            assert_eq!(status.code(), Code::Cancelled, "{status:?}");

            let head = branch::load_latest(repository.clone(), branch)
                .await
                .expect("the branch has a head");
            assert_eq!(head, chain[0], "the head stays where it was");
        }))
        .await;
    }

    #[tokio::test]
    async fn a_push_cancelled_once_its_merge_is_diffed_writes_no_merge() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                lore_revision::state::allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let chain = push_linear_revisions(&repository, branch, Hash::default(), 1..=2).await;
            // Rooted at revision 1 while the latest is 2, so the push has to merge.
            let divergent = serialize_revision_adding_a_file(
                &repository,
                branch,
                chain[0],
                Hash::default(),
                2,
                "merged.txt",
            )
            .await;

            let cancellation = Cancellation::new();
            let request = with_request_cancellation(cancellation.clone(), async {
                setup_execution("test", String::default(), String::default())
            })
            .await;
            let (reached_tx, mut reached) = tokio::sync::mpsc::unbounded_channel();
            let resume = Arc::new(tokio::sync::Notify::new());

            let mut report = PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            );
            let pushing = LORE_CONTEXT.scope(
                request,
                step_push(
                    reached_tx,
                    resume.clone(),
                    push(
                        repository.clone(),
                        None,
                        branch,
                        divergent.revision(),
                        crate::util::test_support::PUSH_ANY,
                        false,
                        true,
                        DEFAULT_HISTORY_STEP_SIZE,
                        RevisionListAcceleration::default(),
                        &mut report,
                    ),
                ),
            );
            let cancelling = async {
                assert_eq!(reached.recv().await, Some(PushStep::MergeDiffed));
                cancellation.cancel();
                resume.notify_one();
            };
            let (result, ()) = tokio::join!(pushing, cancelling);
            let Err(status) = result else {
                panic!("a push cancelled before its merge is applied stops");
            };
            assert_eq!(status.code(), Code::Cancelled, "{status:?}");

            let latest = branch::load_latest(repository.clone(), branch)
                .await
                .expect("the branch has a latest revision");
            assert_eq!(latest, chain[1], "no merge is stored");
        }))
        .await;
    }
}

mod push_outcome_of {
    use super::*;

    #[test]
    fn a_push_that_returned_is_declined_ahead_of_errored_and_completed_otherwise() {
        assert_eq!(
            PushOutcome::of(true, true, PushFailure::Error),
            PushOutcome::Declined
        );
        assert_eq!(
            PushOutcome::of(true, true, PushFailure::None),
            PushOutcome::Declined
        );
        assert_eq!(
            PushOutcome::of(true, false, PushFailure::Error),
            PushOutcome::Error
        );
        assert_eq!(
            PushOutcome::of(true, false, PushFailure::None),
            PushOutcome::Completed
        );
    }

    #[test]
    fn a_push_that_returned_a_cancellation_is_cancelled() {
        assert_eq!(
            PushOutcome::of(true, false, PushFailure::Cancelled),
            PushOutcome::Cancelled
        );
        assert_eq!(
            PushOutcome::of(true, true, PushFailure::Cancelled),
            PushOutcome::Declined
        );
    }

    #[test]
    fn a_push_dropped_before_it_returned_is_cancelled_whatever_it_had_set() {
        assert_eq!(
            PushOutcome::of(false, false, PushFailure::None),
            PushOutcome::Cancelled
        );
        assert_eq!(
            PushOutcome::of(false, true, PushFailure::Error),
            PushOutcome::Cancelled
        );
    }
}

mod summary {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_phase_entered_again_accumulates_and_time_after_finishing_is_not_counted() {
        let mut report = PushReport::new(
            PushHandler::V1,
            Default::default(),
            lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        // A merge whose swap loses goes back to merging onto the new head.
        report.enter(PushPhase::FastForwardMerge);
        tokio::time::advance(Duration::from_secs(2)).await;
        report.enter(PushPhase::Commit);
        tokio::time::advance(Duration::from_secs(1)).await;
        report.enter(PushPhase::FastForwardMerge);
        tokio::time::advance(Duration::from_secs(3)).await;
        report.enter(PushPhase::Commit);
        tokio::time::advance(Duration::from_secs(1)).await;
        report.finish();
        tokio::time::advance(Duration::from_secs(5)).await;

        let summary = report.summary();
        assert_eq!(summary.outcome, PushOutcome::Completed);
        assert_eq!(summary.elapsed, Duration::from_secs(8));
        assert_eq!(summary.phase, PushPhase::Commit);
        assert_eq!(
            summary.phase_duration(PushPhase::Prepare),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            summary.phase_duration(PushPhase::FastForwardMerge),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            summary.phase_duration(PushPhase::Commit),
            Some(Duration::from_secs(2))
        );
        assert_eq!(summary.phase_duration(PushPhase::Verify), None);
    }

    /// A report dropped without finishing is how a cancelled push is recorded, so its
    /// snapshot names the phase it was cut off in and counts that phase up to the drop.
    #[tokio::test(start_paused = true)]
    async fn an_unfinished_report_counts_its_running_phase_up_to_the_snapshot() {
        let mut report = PushReport::new(
            PushHandler::Legacy,
            Default::default(),
            lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        report.enter(PushPhase::Verify);
        tokio::time::advance(Duration::from_secs(7)).await;

        let summary = report.summary();
        assert_eq!(summary.outcome, PushOutcome::Cancelled);
        assert_eq!(summary.elapsed, Duration::from_secs(8));
        assert_eq!(summary.phase, PushPhase::Verify);
        assert_eq!(
            summary.phase_duration(PushPhase::Verify),
            Some(Duration::from_secs(7))
        );
    }
}

mod collect_new_addresses {
    use super::*;

    /// The walks of both parents join into one ascending set holding no address
    /// twice.
    ///
    /// Both walks reach the same state, so everything the merge adds is new against
    /// each parent and arrives at the join twice. The caller splits the join into
    /// batches from its end and queries the store with each, so an address held
    /// twice is a fragment queried twice.
    #[tokio::test]
    async fn a_fragment_both_parent_walks_answer_is_joined_once_in_order() {
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;
            let parent =
                serialize_revision(&repository, branch, Hash::default(), Hash::default(), 1).await;
            let other =
                serialize_revision(&repository, branch, Hash::default(), Hash::default(), 2).await;
            let merge = serialize_merge_with_a_file(
                &repository,
                branch,
                parent.revision(),
                other.revision(),
            )
            .await;

            // Both walks have to answer something in common, or the join has
            // nothing to collapse and what follows holds vacuously.
            let against_parent = state::collect_new_fragments(
                repository.clone(),
                parent.clone(),
                merge.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("collect against the first parent");
            let against_other = state::collect_new_fragments(
                repository.clone(),
                other.clone(),
                merge.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("collect against the second parent");
            let shared = against_parent
                .iter()
                .filter(|address| against_other.contains(address))
                .count();
            assert!(shared > 0, "the two walks have to overlap");

            let collected = collect_new_addresses(
                repository.clone(),
                parent,
                Some(other.clone()),
                merge.clone(),
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("collect against both parents");

            assert!(
                collected.is_sorted(),
                "the join has to be ascending: {collected:?}"
            );
            let mut once = collected.clone();
            once.dedup();
            assert_eq!(
                collected, once,
                "an address both walks answer has to be held once"
            );
            assert!(
                collected.contains(&Address::zero_context_hash(other.revision())),
                "the second parent has to be named among the fragments"
            );
        }))
        .await;
    }

    /// A walk that fails is the answer, even where the walk beside it succeeded.
    ///
    /// Both walks are in flight at once, so the one against the second parent
    /// settles against a store that holds the parent but not the tree under it,
    /// while the one against the first parent has everything it reads. The failure
    /// has to reach the caller as the missing fragment it is rather than be dropped
    /// for the half that answered.
    #[tokio::test]
    async fn a_walk_that_cannot_read_its_parent_fails_the_whole_join() {
        let repository_id = random::<RepositoryId>();

        let (peer_store, peer_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (store, mutable_store, _) = test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let peer = Arc::new(RepositoryContext::new_server_context(
                peer_store.clone(),
                peer_mutable,
                repository_id,
                allow_all_repositories(),
            ));
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable_store,
                repository_id,
                allow_all_repositories(),
            ));

            let branch = create_test_branch(&repository).await;

            // The second parent is written to the peer and only its own two
            // fragments handed over, leaving the tree it names unreadable here.
            let other = serialize_revision_with_a_file(&peer, branch).await;
            hand_over_fragment(&peer_store, &store, repository_id, other.revision()).await;
            hand_over_fragment(&peer_store, &store, repository_id, other.metadata_hash()).await;
            let other = State::deserialize(repository.clone(), other.revision())
                .await
                .expect("deserialize the handed-over parent");

            let parent =
                serialize_revision(&repository, branch, Hash::default(), Hash::default(), 1).await;
            let merge = serialize_merge_with_a_file(
                &repository,
                branch,
                parent.revision(),
                other.revision(),
            )
            .await;

            // The walk against the first parent reads only what is here, so its
            // success is what leaves the failure beside it the only one to report.
            state::collect_new_fragments(
                repository.clone(),
                parent.clone(),
                merge.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("the first parent has to be walkable");

            let Err(status) = collect_new_addresses(
                repository.clone(),
                parent,
                Some(other),
                merge,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            else {
                panic!("a parent whose tree cannot be read cannot be collected against");
            };

            assert_eq!(status.code(), Code::FailedPrecondition);
            assert!(
                status
                    .message()
                    .starts_with("Failed to collect new fragments"),
                "{}",
                status.message()
            );
            let error = lore_transport::ProtocolError::from(status);
            assert!(error.is_address_not_found(), "{error:?}");
        }))
        .await;
    }
}

mod push_protected_action {
    use lore_base::types::Hash;
    use lore_server::hooks::HookDispatcher;
    use lore_telemetry::InstrumentProvider;
    use lore_transport::grpc::REPOSITORY_ID_KEY;
    use opentelemetry::KeyValue;

    use super::*;
    use crate::grpc::push_protected::PUSH_PROTECTED;
    use crate::grpc::push_protected::TIERS;
    use crate::grpc::push_protected::Tier;
    use crate::notification::testing::MockNotificationSender;

    struct TestInstrumentProvider;

    impl InstrumentProvider for TestInstrumentProvider {
        fn namespace(&self) -> &'static str {
            "test"
        }
        fn labels(&self) -> &[KeyValue] {
            &[]
        }
    }

    async fn push_to_protected_branch(
        tier: Tier,
        actions: &'static [&'static str],
        service_account: bool,
    ) -> Result<(), tonic::Status> {
        push_to_branch(tier, actions, service_account, true).await
    }

    async fn push_to_branch(
        tier: Tier,
        actions: &'static [&'static str],
        service_account: bool,
        protected: bool,
    ) -> Result<(), tonic::Status> {
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_pushed()
            .returning(|_, _, _, _, _| ());
        let notification_sender = Arc::new(notification_sender);

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository_id,
                allow_all_repositories(),
            ));
            let main = create_test_branch(&repository).await;
            if protected {
                branch::protect(repository.clone(), main)
                    .await
                    .expect("should protect");
            }
            let state =
                serialize_revision(&repository, main, Hash::default(), Hash::default(), 1).await;

            let mut request = tonic::Request::new(lore_proto::BranchPushRequest {
                branch: main.into(),
                revision: state.revision().into(),
                force: false,
                fast_forward_merge: false,
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository_id.data()),
            );
            let mut request = tier.with_token(request, repository_id, actions);
            if service_account {
                // Replaces the claims with a token whose only privilege is the removed claim.
                // The empty `resources` claim keeps it an access token, which every tier
                // answers in place.
                request
                    .extensions_mut()
                    .insert(lore_server::auth::jwt::AuthorizationToken {
                        user_id: "service-bot".into(),
                        is_service_account: Some(true),
                        resources: Some(vec![]),
                        ..Default::default()
                    });
            }

            let hook_dispatcher = HookDispatcher::empty();
            handler(
                request,
                tier.authorizer(),
                immutable_store.clone(),
                None,
                mutable_store.clone(),
                notification_sender.clone(),
                &hook_dispatcher,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
                &TestInstrumentProvider,
            )
            .await
            .map(|_| ())
        }))
        .await
    }

    #[tokio::test]
    async fn the_action_bypasses_protection() {
        for tier in TIERS {
            push_to_protected_branch(tier, &[PUSH_PROTECTED], false)
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: holder of the action should push: {err}"));
        }
    }

    #[tokio::test]
    async fn without_the_action_a_protected_branch_is_denied() {
        for tier in TIERS {
            let err = push_to_protected_branch(tier, &["read", "write"], false)
                .await
                .expect_err("a caller without the action must not push");
            assert_eq!(err.code(), Code::PermissionDenied, "{tier:?}");
        }
    }

    #[tokio::test]
    async fn the_service_account_claim_no_longer_bypasses_protection() {
        for tier in TIERS {
            let err = push_to_protected_branch(tier, &[], true)
                .await
                .expect_err("the claim alone must not waive protection");
            assert_eq!(err.code(), Code::PermissionDenied, "{tier:?}");
        }
    }

    /// An unprotected branch needs `write`, and only `write`: `push-protected`
    /// answers for protected branches. Tier 1 is left out, since it grants
    /// `write` to every token.
    #[tokio::test]
    async fn an_unprotected_branch_needs_write() {
        for tier in [Tier::Resource, Tier::AuthClient] {
            push_to_branch(tier, &["write"], false, false)
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: `write` should push: {err}"));
            for actions in [&["read"][..], &[PUSH_PROTECTED][..]] {
                let err = push_to_branch(tier, actions, false, false)
                    .await
                    .expect_err("an unprotected push needs `write`");
                assert_eq!(err.code(), Code::PermissionDenied, "{tier:?} {actions:?}");
            }
        }
    }
}

mod refused_names {
    use lore_revision::node::MAX_NODE_NAME_LEN;

    use super::*;

    /// Names the store rules refuse, as the bytes a name table holds.
    const REFUSED: [&[u8]; 11] = [
        b"\xff",
        b"a\0b",
        b"",
        b".",
        b"..",
        b"a/b",
        b"a\\b",
        b"\0a",
        b"C:",
        b".lore",
        &[b'n'; MAX_NODE_NAME_LEN + 1],
    ];

    /// Runs `body` against a server repository over fresh stores, with a branch on it.
    async fn with_branch<F, Fut>(body: F)
    where
        F: FnOnce(Arc<RepositoryContext>, BranchId) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            body(repository, branch).await;
        }))
        .await;
    }

    /// A revision of `branch` on `parent`, and on `other` where it is not zero, that adds the files
    /// `added` at the root, then names each node `planted` lists, by its name, with the bytes
    /// beside it.
    async fn revision(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        parent: Hash,
        other: Hash,
        added: &[&str],
        planted: &[(&str, &[u8])],
    ) -> Hash {
        let state = if parent.is_zero() {
            new_revision(repository, branch, parent, other, 1).await
        } else {
            let state = State::deserialize(repository.clone(), parent)
                .await
                .expect("load the parent");
            state.set_parent_self(parent);
            if !other.is_zero() {
                state.set_parent_other(other);
            }
            state.set_revision_number(state.revision_number() + 1);
            state
        };
        for name in added {
            state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        flags: NodeFlags::File.bits(),
                        name_hash: lore_storage::hash::hash_string(name),
                        ..Default::default()
                    },
                    name,
                )
                .await
                .expect("add the file");
        }
        for (name, bytes) in planted {
            let node = node_at(repository, &state, name).await;
            state
                .plant_node_name_for_tests(repository.clone(), node, bytes)
                .await;
        }
        state
            .serialize(repository.clone(), &get_write_token())
            .await
            .expect("serialize the revision")
    }

    async fn push_revision(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
    ) -> Result<PushResult, tonic::Status> {
        push(
            repository.clone(),
            None,
            branch,
            revision,
            crate::util::test_support::PUSH_ANY,
            false,
            false,
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
            &mut PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            ),
        )
        .await
    }

    /// The status a push of `revision` to `branch` fails with.
    async fn push_refused(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
    ) -> tonic::Status {
        let Err(status) = push_revision(repository, branch, revision).await else {
            panic!("the push must fail");
        };
        status
    }

    async fn latest(repository: &Arc<RepositoryContext>, branch: BranchId) -> Hash {
        branch::load_latest(repository.clone(), branch)
            .await
            .expect("load the latest revision")
    }

    /// The latest holds `keep.txt`; a push of a revision adding `new.txt` under each refused name
    /// fails as an invalid argument, and the latest stays where it was. Under a valid name the
    /// push succeeds.
    #[tokio::test]
    async fn a_push_introducing_a_refused_name_fails_and_leaves_the_latest() {
        with_branch(|repository, branch| async move {
            let base = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["keep.txt"],
                &[],
            )
            .await;
            let base = push_revision(&repository, branch, base)
                .await
                .expect("the first push")
                .revision;
            for name in REFUSED {
                let next = revision(
                    &repository,
                    branch,
                    base,
                    Hash::default(),
                    &["new.txt"],
                    &[("new.txt", name)],
                )
                .await;
                let status = push_refused(&repository, branch, next).await;
                assert_eq!(status.code(), Code::InvalidArgument, "{name:?}");
                assert_eq!(latest(&repository, branch).await, base, "{name:?}");
            }
            let next = revision(
                &repository,
                branch,
                base,
                Hash::default(),
                &["new.txt"],
                &[],
            )
            .await;
            push_revision(&repository, branch, next)
                .await
                .expect("a valid name is pushed");
        })
        .await;
    }

    /// A first push, to a branch with no latest, of a revision holding a refused name fails.
    #[tokio::test]
    async fn a_first_push_holding_a_refused_name_fails() {
        with_branch(|repository, branch| async move {
            let first = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["a.txt"],
                &[("a.txt", b"a/b")],
            )
            .await;
            let status = push_refused(&repository, branch, first).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert!(latest(&repository, branch).await.is_zero());
        })
        .await;
    }

    /// A push renaming a file of the latest in place to a refused name fails.
    #[tokio::test]
    async fn a_push_renaming_a_file_to_a_refused_name_fails() {
        with_branch(|repository, branch| async move {
            let base = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["a.txt"],
                &[],
            )
            .await;
            let base = push_revision(&repository, branch, base)
                .await
                .expect("the first push")
                .revision;
            let next = revision(
                &repository,
                branch,
                base,
                Hash::default(),
                &[],
                &[("a.txt", b"..")],
            )
            .await;
            let status = push_refused(&repository, branch, next).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(latest(&repository, branch).await, base);
        })
        .await;
    }

    /// The latest holds `a/b`, stored before the check: a push adding a file beside it succeeds.
    #[tokio::test]
    async fn a_refused_name_the_latest_holds_does_not_block_a_push() {
        with_branch(|repository, branch| async move {
            let base = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["a.txt"],
                &[("a.txt", b"a/b")],
            )
            .await;
            try_store_latest(repository.clone(), branch, Hash::default(), base)
                .await
                .expect("store the latest");
            let next = revision(&repository, branch, base, Hash::default(), &["c.txt"], &[]).await;
            let pushed = push_revision(&repository, branch, next)
                .await
                .expect("a push beside a held name succeeds");
            assert_eq!(latest(&repository, branch).await, pushed.revision);
        })
        .await;
    }

    /// A merge on the latest and another line that introduces a refused name fails, as any push
    /// does.
    #[tokio::test]
    async fn a_merge_introducing_a_refused_name_fails() {
        with_branch(|repository, branch| async move {
            let base = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["a.txt"],
                &[],
            )
            .await;
            let base = push_revision(&repository, branch, base)
                .await
                .expect("the first push")
                .revision;
            let other = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["b.txt"],
                &[],
            )
            .await;
            let merge = revision(
                &repository,
                branch,
                base,
                other,
                &["b.txt"],
                &[("b.txt", b"\xff")],
            )
            .await;
            let status = push_refused(&repository, branch, merge).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(latest(&repository, branch).await, base);
        })
        .await;
    }

    /// A fast-forward merge push of a revision two ahead, whose first revision introduces a refused
    /// name, fails both onto an unmoved latest, where it is stored, and onto a moved one, where it
    /// is merged. The latest stays where it was.
    #[tokio::test]
    async fn a_fast_forward_merge_push_of_a_refused_name_below_the_pushed_revision_fails() {
        with_branch(|repository, branch| async move {
            let base = revision(
                &repository,
                branch,
                Hash::default(),
                Hash::default(),
                &["keep.txt"],
                &[],
            )
            .await;
            let base = push_revision(&repository, branch, base)
                .await
                .expect("the first push")
                .revision;
            let moved = revision(
                &repository,
                branch,
                base,
                Hash::default(),
                &["other.txt"],
                &[],
            )
            .await;
            for move_latest in [false, true] {
                if move_latest {
                    push_revision(&repository, branch, moved)
                        .await
                        .expect("move the latest");
                }
                let held = latest(&repository, branch).await;
                let first = revision(
                    &repository,
                    branch,
                    base,
                    Hash::default(),
                    &["new.txt"],
                    &[("new.txt", b"a/b")],
                )
                .await;
                let tip = revision(
                    &repository,
                    branch,
                    first,
                    Hash::default(),
                    &["tip.txt"],
                    &[],
                )
                .await;
                let Err(status) = push_fast_forward_merge(&repository, branch, tip).await else {
                    panic!("the push must fail, latest moved: {move_latest}");
                };
                assert_eq!(
                    status.code(),
                    Code::InvalidArgument,
                    "latest moved: {move_latest}"
                );
                assert_eq!(
                    latest(&repository, branch).await,
                    held,
                    "latest moved: {move_latest}"
                );
            }
        })
        .await;
    }

    async fn push_fast_forward_merge(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
    ) -> Result<PushResult, tonic::Status> {
        push(
            repository.clone(),
            None,
            branch,
            revision,
            crate::util::test_support::PUSH_ANY,
            false,
            true,
            DEFAULT_HISTORY_STEP_SIZE,
            RevisionListAcceleration::default(),
            &mut PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            ),
        )
        .await
    }
}
