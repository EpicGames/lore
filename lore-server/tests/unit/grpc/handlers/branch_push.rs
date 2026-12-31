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
use lore_revision::link::LinkFlags;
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

use crate::store::test_support::FAILED_READS;
use crate::store::test_support::server_context;
use crate::store::test_support::test_store_create;
use crate::store::test_support::with_blob_fault;

async fn create_test_branch(repository: &Arc<RepositoryContext>) -> BranchId {
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    create_branch(repository, branch_id).await;
    branch_id
}

/// Creates the branch `branch_id` in `repository`.
async fn create_branch(repository: &Arc<RepositoryContext>, branch_id: BranchId) {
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
    /// Adds a file at the path, with its directories, whose content is the address, of the size.
    AddNaming(&'static str, Address, u64),
    /// Replaces the content of the file at the path with the address, of the size.
    Write(&'static str, Address, u64),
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
    add_file_naming(repository, state, path, address, path.len() as u64).await;
}

/// Adds the file at `path` to `state` whose content is `address`, of `size` bytes, with each of
/// its directories `state` lacks, which take mode 0, the mode staging gives a directory.
async fn add_file_naming(
    repository: &Arc<RepositoryContext>,
    state: &State,
    path: &str,
    address: Address,
    size: u64,
) {
    let mut parent = ROOT_NODE;
    let (directories, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut at = String::new();
    for directory in directories
        .split('/')
        .filter(|directory| !directory.is_empty())
    {
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(directory);
        parent = match state.find_node_link(repository.clone(), &at).await {
            Ok(link) if link.is_valid() => link.node,
            _ => {
                let node = Node {
                    name_hash: lore_storage::hash::hash_string(directory),
                    ..Default::default()
                };
                add_staged(repository, state, parent, node, directory).await
            }
        };
    }
    let node = Node {
        flags: NodeFlags::File.bits(),
        mode: 0o644,
        size,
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
    commit_merge(repository, branch, parent, Hash::default(), changes).await
}

/// [`commit_files`], the revision naming `parent_other` as its second parent where it is not zero.
async fn commit_merge(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    parent_other: Hash,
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
            Change::AddNaming(path, address, size) => {
                add_file_naming(repository, &state, path, address, size).await;
            }
            Change::Write(path, address, size) => {
                let node = node_at(repository, &state, path).await;
                let content = lore_revision::state::Content {
                    mode: 0o644,
                    size,
                    address,
                };
                state
                    .node_modify_staged(repository, node, &content)
                    .await
                    .expect("write the file");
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
        parent_other,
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
    hand_over_address(source, target, repository, Address::zero_context_hash(hash)).await;
}

/// Copy the fragment at `address` alone, leaving everything it references absent in `target`.
async fn hand_over_address(
    source: &Arc<dyn lore_storage::ImmutableStore>,
    target: &Arc<dyn lore_storage::ImmutableStore>,
    repository: RepositoryId,
    address: Address,
) {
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

/// Pushes `revision` to `branch`, storing it onto the latest revision.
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

    /// What a push of a merge holding a file reads of the merge and its parent.
    #[derive(Clone, Copy, Debug)]
    enum PushRead {
        /// The state of the merge.
        Incoming,
        /// The state of its other parent.
        OtherParent,
        /// The node block addresses of the merge, which collecting its fragments reads.
        NodeBlocks,
    }

    /// A push for which the store fails to read the pushed revision, its other parent or its tree
    /// answers the failure, never `NOT_FOUND`, which would have the client create the branch again,
    /// nor a missing fragment, which would have it send fragments the server holds.
    ///
    /// The clock is paused, so a throttled read's back-off passes at once.
    #[tokio::test(start_paused = true)]
    async fn a_push_whose_read_fails_answers_the_failure() {
        for read in [
            PushRead::Incoming,
            PushRead::OtherParent,
            PushRead::NodeBlocks,
        ] {
            for (fault, code) in FAILED_READS {
                let repository_id = random::<RepositoryId>();
                let (store, mutable_store, execution) =
                    test_store_create().await.expect("Failed to create stores");

                Box::pin(LORE_CONTEXT.scope(execution, async move {
                    let context =
                        server_context(store.clone(), mutable_store.clone(), repository_id);
                    let branch = create_test_branch(&context).await;
                    let other =
                        serialize_revision(&context, branch, Hash::default(), Hash::default(), 1)
                            .await;
                    let merge = serialize_merge_with_a_file(
                        &context,
                        branch,
                        Hash::default(),
                        other.revision(),
                    )
                    .await;
                    let hash = match read {
                        PushRead::Incoming => merge.revision(),
                        PushRead::OtherParent => other.revision(),
                        PushRead::NodeBlocks => {
                            let tree = merge.tree(context.clone()).await;
                            tree.expect("the tree of the merge").hash_node
                        }
                    };
                    let faulty = with_blob_fault(&store, repository_id, hash, fault).await;

                    let pushed = push_revision(
                        &server_context(faulty, mutable_store, repository_id),
                        branch,
                        merge.revision(),
                    )
                    .await;

                    assert_eq!(
                        pushed.map(drop).map_err(|status| status.code()),
                        Err(code),
                        "{read:?} {fault:?}"
                    );
                }))
                .await;
            }
        }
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
            assert_eq!(result.outcome, HeadOutcome::Stored);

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
            assert_eq!(result.outcome, HeadOutcome::Stored);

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
            assert_eq!(result.outcome, HeadOutcome::FastForwardMerged);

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

    /// A name, and for a link its pin, flags and branch, which [`serialize_revision_linking`]
    /// places.
    type LinkingEntry<'a> = (&'a str, Option<(Hash, LinkFlags, BranchId)>);

    /// A revision on `parent`, numbered `number`, holding each of `entries` in that order: a name
    /// and, for a link mounting the root of `linked`, its pin, flags and branch, or none for a
    /// file.
    async fn serialize_revision_linking(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        parent: Hash,
        number: u64,
        linked: RepositoryId,
        entries: &[LinkingEntry<'_>],
    ) -> Hash {
        let state = new_revision(repository, branch, parent, Hash::default(), number).await;
        for &(name, link) in entries {
            let Some((pin, flags, link_branch)) = link else {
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
                continue;
            };
            let link = state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        flags: NodeFlags::Link.bits(),
                        child: ROOT_NODE,
                        address: Address {
                            hash: pin,
                            context: linked.into(),
                        },
                        name_hash: lore_storage::hash::hash_string(name),
                        ..Default::default()
                    },
                    name,
                )
                .await
                .expect("add the link node");
            state
                .link_add(repository.clone(), linked, link_branch, pin, link, flags)
                .await
                .expect("register the link");
        }
        state
            .serialize(repository.clone(), &get_write_token())
            .await
            .expect("serialize state")
    }

    /// A fast-forward merge onto a latest revision that added a file is declined as changing a
    /// linked repository where the incoming revision moves a link of its parent to a linked
    /// revision whose mounted tree is the same, or changes the link's flags or branch. It lands
    /// with the incoming revision's links where it adds or removes a link, or keeps every link,
    /// registered alike or at other nodes.
    #[tokio::test]
    async fn a_fast_forward_merge_is_declined_where_it_moves_a_pin_and_lands_the_incoming_links_otherwise()
     {
        type Entries = &'static [(&'static str, Option<(usize, LinkFlags, u8)>)];
        const M: Option<(usize, LinkFlags, u8)> = Some((0, LinkFlags::NoFlags, 0));
        let cases: [(&str, Entries, Entries, HeadOutcome); 7] = [
            (
                "a pin move",
                &[("v-m", M)],
                &[("v-m", Some((1, LinkFlags::NoFlags, 0)))],
                HeadOutcome::Declined(DeclineReason::ChangesLinkedRepository),
            ),
            (
                "a link added",
                &[("v-m", M)],
                &[("v-m", M), ("v-n", M)],
                HeadOutcome::FastForwardMerged,
            ),
            (
                "a link removed",
                &[("v-m", M), ("v-n", M)],
                &[("v-m", M)],
                HeadOutcome::FastForwardMerged,
            ),
            (
                "a flags change",
                &[("v-m", M)],
                &[("v-m", Some((0, LinkFlags::DisableAutoFollow, 0)))],
                HeadOutcome::Declined(DeclineReason::ChangesLinkedRepository),
            ),
            (
                "a branch change",
                &[("v-m", M)],
                &[("v-m", Some((0, LinkFlags::NoFlags, 7)))],
                HeadOutcome::Declined(DeclineReason::ChangesLinkedRepository),
            ),
            (
                "links registered alike",
                &[("v-m", M)],
                &[("v-m", M), ("merged.txt", None)],
                HeadOutcome::FastForwardMerged,
            ),
            (
                "links registered at other nodes",
                &[("v-m", M)],
                &[("merged.txt", None), ("v-m", M)],
                HeadOutcome::FastForwardMerged,
            ),
        ];
        for (case, base_entries, incoming_entries, outcome) in cases {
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
                let linked = random::<RepositoryId>();
                let linked_repository = repository.to_link_context(linked).await;
                let mut pins = Vec::new();
                for number in 1..=2 {
                    pins.push(
                        serialize_revision_adding_a_file(
                            &linked_repository,
                            BranchId::default(),
                            pins.last().copied().unwrap_or_default(),
                            Hash::default(),
                            number,
                            "x.txt",
                        )
                        .await
                        .revision(),
                    );
                }
                let pinned = |entries: Entries| {
                    entries
                        .iter()
                        .map(|&(name, link)| {
                            (
                                name,
                                link.map(|(pin, flags, branch)| {
                                    (pins[pin], flags, BranchId::from([branch; 16]))
                                }),
                            )
                        })
                        .collect::<Vec<_>>()
                };
                let base = serialize_revision_linking(
                    &repository,
                    branch,
                    Hash::default(),
                    1,
                    linked,
                    &pinned(base_entries),
                )
                .await;
                try_store_latest(repository.clone(), branch, Hash::default(), base)
                    .await
                    .expect("store the base");
                let latest =
                    commit_files(&repository, branch, base, &[Change::Add("other.txt")]).await;
                let incoming = serialize_revision_linking(
                    &repository,
                    branch,
                    base,
                    2,
                    linked,
                    &pinned(incoming_entries),
                )
                .await;

                let result = push(
                    repository.clone(),
                    None,
                    branch,
                    incoming,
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
                .expect("push");

                assert_eq!(result.outcome, outcome, "{case}");
                let stored = branch::load_latest(repository.clone(), branch)
                    .await
                    .expect("load the latest revision");
                if outcome == HeadOutcome::FastForwardMerged {
                    let pins = |revision| {
                        let repository = repository.clone();
                        async move {
                            let mut pins: Vec<Hash> = State::deserialize(repository.clone(), revision)
                                .await
                                .expect("load the revision")
                                .link_list(repository)
                                .await
                                .expect("list the links")
                                .into_iter()
                                .map(|row| row.signature)
                                .collect();
                            pins.sort();
                            pins
                        }
                    };
                    assert_eq!(pins(stored).await, pins(incoming).await, "{case}");
                    assert_ne!(stored, latest, "{case}");
                } else {
                    assert_eq!((result.revision, stored), (latest, latest), "{case}");
                }
            }))
            .await;
        }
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

    /// Sets the file metadata blob of `node` in `state` to `metadata`.
    async fn set_file_metadata(
        repository: &Arc<RepositoryContext>,
        state: &State,
        node: NodeID,
        metadata: Hash,
    ) {
        let metadata_node = node_to_file_metadata(node);
        let block_index = NodeFileMetadataBlock::index(metadata_node);
        let block = state
            .block_file_metadata(repository.clone(), block_index)
            .await
            .expect("Failed to read the file metadata block");
        block
            .write()
            .node(NodeFileMetadata::index(metadata_node))
            .metadata = metadata;
        block.write().mark_dirty();
        state.block_file_metadata_modified(block, block_index);
        state.mark_dirty();
    }

    /// A push adding a file in a slot no node of its parent uses, whose metadata blob the parent
    /// held for that slot and the server does not hold, is refused naming the blob's address,
    /// and leaves the latest revision.
    #[tokio::test]
    async fn a_node_added_in_a_slot_holding_its_metadata_unused_names_the_missing_blob() {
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
            let blob = random::<Hash>();
            let file = |name: &str| Node {
                flags: NodeFlags::File.bits(),
                name_hash: lore_storage::hash::hash_string(name),
                ..Default::default()
            };

            let parent =
                new_revision(&repository, branch, Hash::default(), Hash::default(), 1).await;
            let discarded = parent
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    file("discarded"),
                    "discarded",
                )
                .await
                .expect("node_add");
            state::node_discard_fused(parent.clone(), repository.clone(), discarded)
                .await
                .expect("discard the node");
            set_file_metadata(&repository, &parent, discarded, blob).await;
            parent
                .serialize(repository.clone(), &get_write_token())
                .await
                .expect("serialize state");
            let latest = push_revision(&repository, branch, parent.revision())
                .await
                .expect("a blob in a slot no node uses is not collected")
                .revision;

            let state = State::deserialize(repository.clone(), latest)
                .await
                .expect("load the parent");
            state.set_parent_self(latest);
            state.set_revision_number(2);
            let added = state
                .node_add(repository.clone(), ROOT_NODE, file("added"), "added")
                .await
                .expect("node_add");
            assert_eq!(added, discarded, "the add takes the slot no node uses");
            set_file_metadata(&repository, &state, added, blob).await;
            state
                .serialize(repository.clone(), &get_write_token())
                .await
                .expect("serialize state");

            let Err(status) = push_revision(&repository, branch, state.revision()).await else {
                panic!("a revision whose added node names a missing blob cannot be pushed");
            };
            assert_eq!(status.code(), Code::FailedPrecondition);
            match lore_transport::ProtocolError::from(status) {
                lore_transport::ProtocolError::AddressNotFound(named) => assert_eq!(
                    named.address,
                    lore_base::error::AddressNotFound::from(Address::zero_context_hash(blob))
                        .address,
                ),
                error => panic!("a missing blob is refused as one: {error:?}"),
            }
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
            assert_eq!(result.outcome, HeadOutcome::FastForwardMerged);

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
            .expect("read the delta");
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
    pub(super) async fn history_of(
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
            assert_eq!(result.outcome, HeadOutcome::FastForwardMerged);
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
            assert_eq!(
                push_merging(&repository, branch, deleting).await.outcome,
                HeadOutcome::FastForwardMerged
            );
            let moving = commit_unpushed(
                &repository,
                branch,
                base,
                &[Change::Move("dir/a.txt", "dir/z.txt")],
            )
            .await;

            assert_eq!(
                push_merging(&repository, branch, moving).await.outcome,
                HeadOutcome::Declined(DeclineReason::Conflicts)
            );
        }))
        .await;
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
            assert_eq!(
                result.outcome,
                HeadOutcome::Declined(DeclineReason::NotFastForward)
            );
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
            assert_eq!(result.outcome, HeadOutcome::Stored);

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
            assert_eq!(result.outcome, HeadOutcome::FastForwardMerged);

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
            assert_eq!(result.outcome, HeadOutcome::FastForwardMerged);

            let summary = report.summary();
            assert_eq!(summary.merge_prefetch.runs, 1, "{}", summary.merge_prefetch);
        }))
        .await;
    }
}

mod missing_content {
    use std::collections::BTreeSet;

    use lore_base::error::AddressNotFound;
    use lore_storage::FragmentReference;
    use lore_storage::ImmutableStore;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;
    use lore_storage::test_util::LEAF_SIZE;
    use lore_storage::test_util::put_leaf;
    use lore_storage::test_util::put_list;
    use lore_transport::ProtocolError;

    use super::*;
    use crate::store::test_support::durable_test_store_create;

    /// A client's repository, whose store records each address stored in it, and a server's
    /// repository of the same id, with one branch in both.
    struct Peers {
        client: Arc<RepositoryContext>,
        client_store: Arc<dyn ImmutableStore>,
        stored: Arc<std::sync::Mutex<BTreeSet<Address>>>,
        server: Arc<RepositoryContext>,
        server_store: Arc<dyn ImmutableStore>,
        branch: BranchId,
        /// Which store the server reads, for the messages of failed assertions.
        server_kind: &'static str,
    }

    impl Peers {
        /// The peers over a new client store and the server store `server_stores` creates.
        async fn new(
            server_stores: (Arc<dyn ImmutableStore>, Arc<dyn lore_storage::MutableStore>),
            server_kind: &'static str,
        ) -> Self {
            let (client_store, client_mutable, _) =
                test_store_create().await.expect("Failed to create stores");
            let stored: Arc<std::sync::Mutex<BTreeSet<Address>>> = Arc::default();
            let recording = stored.clone();
            let hooked =
                HookedImmutableStore::wrap(client_store.clone(), move |call, _, address| {
                    if call == ImmutableCall::Put {
                        recording.lock().unwrap().insert(address);
                    }
                    Ok(())
                });
            let id = random::<RepositoryId>();
            let client = Arc::new(RepositoryContext::new_server_context(
                hooked,
                client_mutable,
                id,
                allow_all_repositories(),
            ));
            let (server_store, server_mutable) = server_stores;
            let server = Arc::new(RepositoryContext::new_server_context(
                server_store.clone(),
                server_mutable,
                id,
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&server).await;
            create_branch(&client, branch).await;
            Self {
                client,
                client_store,
                stored,
                server,
                server_store,
                branch,
                server_kind,
            }
        }

        /// Hands the server every fragment stored in the client's store but those of `missing`.
        async fn hand_over_all_but(&self, missing: &[Address]) {
            let stored = self.stored.lock().unwrap().clone();
            for address in stored
                .into_iter()
                .filter(|address| !missing.contains(address))
            {
                self.hand_over(address).await;
            }
        }

        /// Hands the server the fragment at `address` the client's store holds.
        async fn hand_over(&self, address: Address) {
            hand_over_address(
                &self.client_store,
                &self.server_store,
                self.server.id,
                address,
            )
            .await;
        }

        /// Pushes `revision` to the branch of the server, as a client pushes it.
        async fn push(&self, revision: Hash) -> Result<PushResult, tonic::Status> {
            push(
                self.server.clone(),
                None,
                self.branch,
                revision,
                crate::util::test_support::PUSH_ANY,
                false,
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
        }

        /// The latest revision of the branch on the server.
        async fn latest(&self) -> Hash {
            branch::load_latest(self.server.clone(), self.branch)
                .await
                .expect("load the latest revision")
        }

        /// Hands the server every fragment of `revision` and pushes it.
        async fn push_whole(&self, revision: Hash) {
            self.hand_over_all_but(&[]).await;
            self.assert_pushes(revision).await;
        }

        /// Pushes `revision`, which the server holds whole: the push stores it as the latest.
        async fn assert_pushes(&self, revision: Hash) {
            let pushed = self.push(revision).await.unwrap_or_else(|status| {
                panic!("{}: the push stores: {status:?}", self.server_kind)
            });
            assert_eq!(pushed.revision, revision, "{}", self.server_kind);
            assert_eq!(self.latest().await, revision, "{}", self.server_kind);
        }

        /// Hands the server every fragment of `revision` but `missing`, and checks that the push
        /// is refused as `FAILED_PRECONDITION` naming `missing`, the latest left where it was; then
        /// hands it `missing` and checks that the same push stores it.
        async fn assert_decided_by(&self, revision: Hash, missing: Address) {
            assert!(
                self.stored.lock().unwrap().contains(&missing),
                "the client holds the fragment the push lacks"
            );
            self.hand_over_all_but(&[missing]).await;
            let latest = self.latest().await;
            let status = self.push(revision).await.err().unwrap_or_else(|| {
                panic!("{}: a push lacking {missing} is refused", self.server_kind)
            });
            assert_eq!(
                status.code(),
                Code::FailedPrecondition,
                "{}: {status:?}",
                self.server_kind
            );
            match ProtocolError::from(status) {
                ProtocolError::AddressNotFound(named) => assert_eq!(
                    named.address,
                    AddressNotFound::from(missing).address,
                    "{}: the refusal names {missing}",
                    self.server_kind
                ),
                error => panic!(
                    "{}: a missing fragment is refused as one: {error:?}",
                    self.server_kind
                ),
            }
            assert_eq!(self.latest().await, latest, "{}", self.server_kind);
            self.hand_over(missing).await;
            self.assert_pushes(revision).await;
        }

        /// A fragment of `payload`, with `flags`, declaring `size_content` bytes, stored in the
        /// client's store under `context`.
        async fn put_in(
            &self,
            context: Context,
            payload: Vec<u8>,
            flags: u32,
            size_content: u64,
        ) -> Address {
            let address = Address {
                context,
                hash: lore_storage::hash::hash_slice(&payload),
            };
            self.client
                .immutable_store()
                .put(
                    self.client.id,
                    address,
                    lore_storage::Fragment {
                        flags,
                        size_payload: payload.len() as u32,
                        size_content,
                    },
                    Some(bytes::Bytes::from(payload)),
                    false,
                )
                .await
                .expect("store a fragment");
            address
        }

        /// A list of leaves of [`LEAF_SIZE`] bytes from the seed `first`, `count` of them, stored
        /// in the client's store under `context`, and its leaves.
        async fn list_in(
            &self,
            context: Context,
            first: u64,
            count: u64,
        ) -> (Address, Vec<Address>) {
            let mut leaves = Vec::new();
            let mut entries = Vec::new();
            for (index, seed) in (first..first + count).enumerate() {
                let mut payload = vec![0u8; LEAF_SIZE as usize];
                payload[..8].copy_from_slice(&seed.to_le_bytes());
                let leaf = self.put_in(context, payload, 0, LEAF_SIZE).await;
                entries.push(FragmentReference {
                    hash: leaf.hash,
                    offset_content: index as u64 * LEAF_SIZE,
                });
                leaves.push(leaf);
            }
            let list = self
                .put_in(
                    context,
                    zerocopy::IntoBytes::as_bytes(entries.as_slice()).to_vec(),
                    lore_storage::FragmentFlags::PayloadFragmented.bits(),
                    count * LEAF_SIZE,
                )
                .await;
            (list, leaves)
        }

        /// A stored leaf of [`LEAF_SIZE`] bytes in the client's store that `seed` makes distinct.
        async fn leaf(&self, seed: u64) -> Hash {
            put_leaf(&self.client.immutable_store(), self.client.id, seed, true).await
        }

        /// Stored leaves in the client's store of the seeds from `first`, `count` of them.
        async fn leaves(&self, first: u64, count: usize) -> Vec<Hash> {
            let mut leaves = Vec::with_capacity(count);
            for seed in first..first + count as u64 {
                leaves.push(self.leaf(seed).await);
            }
            leaves
        }

        /// A list stored in the client's store of `leaves`, each [`LEAF_SIZE`] bytes from
        /// `offset`.
        async fn list_of(&self, leaves: &[Hash], offset: u64) -> Address {
            let entries: Vec<(Hash, u64)> = leaves
                .iter()
                .zip((offset..).step_by(LEAF_SIZE as usize))
                .map(|(&hash, offset)| (hash, offset))
                .collect();
            put_list(
                &self.client.immutable_store(),
                self.client.id,
                &entries,
                leaves.len() as u64 * LEAF_SIZE,
            )
            .await
        }
    }

    /// Runs `test` on peers whose server reads a store that answers durable only a fragment
    /// stored with that flag, then on peers whose server reads a store that answers every
    /// fragment it holds as durable, as a server's store does.
    async fn with_peers<F, Fut>(test: F)
    where
        F: Fn(Peers) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (plain, plain_mutable, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (durable, durable_mutable, _) = durable_test_store_create()
            .await
            .expect("Failed to create stores");
        Box::pin(LORE_CONTEXT.scope(execution, async move {
            test(Peers::new((plain, plain_mutable), "a store durable by flag").await).await;
            test(Peers::new((durable, durable_mutable), "a store durable throughout").await).await;
        }))
        .await;
    }

    /// The addresses of the entries of the fragment list at `list`, which the client holds,
    /// under the context of `list`.
    async fn entries_of(peers: &Peers, list: Address) -> Vec<Address> {
        let data = peers
            .client_store
            .clone()
            .get(peers.client.id, list)
            .await
            .expect("read the list");
        let payload = data.payload.expect("the list's payload");
        payload
            .as_type_slice::<FragmentReference>()
            .iter()
            .map(|entry| Address {
                context: list.context,
                hash: entry.hash,
            })
            .collect()
    }

    /// The width of a sublist of three leaves.
    const SUBLIST: u64 = 3 * LEAF_SIZE;

    /// A list of three lists of three leaves each, stored in the client's store from the seed
    /// `first`, the sublists, and the leaves of the second.
    async fn list_of_lists(peers: &Peers, first: u64) -> (Address, Vec<Address>, Vec<Address>) {
        let mut sublists = Vec::new();
        let mut second = Vec::new();
        for index in 0..3u64 {
            let leaves = peers.leaves(first + 3 * index, 3).await;
            if index == 1 {
                second = leaves
                    .iter()
                    .map(|&hash| Address::zero_context_hash(hash))
                    .collect();
            }
            sublists.push(peers.list_of(&leaves, index * SUBLIST).await);
        }
        let entries: Vec<(Hash, u64)> = sublists
            .iter()
            .zip((0..).step_by(SUBLIST as usize))
            .map(|(list, offset)| (list.hash, offset))
            .collect();
        let top = put_list(
            &peers.client.immutable_store(),
            peers.client.id,
            &entries,
            3 * SUBLIST,
        )
        .await;
        (top, sublists, second)
    }

    /// A push of a file whose content is one fragment the server lacks is refused naming it.
    #[tokio::test]
    async fn a_push_lacking_the_one_fragment_of_a_file_is_refused_naming_it() {
        with_peers(|peers| async move {
            let content = Address::zero_context_hash(peers.leaf(1).await);
            let revision = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming("file.bin", content, LEAF_SIZE)],
            )
            .await;
            peers.assert_decided_by(revision, content).await;
        })
        .await;
    }

    /// A push of a file written large enough for a fragment list, lacking a leaf of the list
    /// after the first, is refused naming that leaf.
    #[tokio::test]
    async fn a_push_lacking_a_later_leaf_of_a_written_file_is_refused_naming_it() {
        with_peers(|peers| async move {
            let size = 8 * lore_storage::FRAGMENT_SIZE_THRESHOLD;
            let mut state = 0x9e37_79b9_7f4a_7c15u64;
            let bytes: Vec<u8> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let file = Context::from(uuid::Uuid::from_u64_pair(7, 0));
            let content = lore_revision::immutable::write(
                peers.client.clone(),
                file,
                bytes::Bytes::from(bytes),
                lore_storage::WriteOptions::default(),
            )
            .await
            .expect("write the file content");
            let leaves = entries_of(&peers, content).await;
            assert!(leaves.len() > 2, "the content is a list of leaves");
            let revision = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming("large.bin", content, size as u64)],
            )
            .await;
            peers.assert_decided_by(revision, leaves[1]).await;
        })
        .await;
    }

    /// A push of a file whose content is a list of lists, built as a write stores one, lacking
    /// the second sublist is refused naming that sublist.
    #[tokio::test]
    async fn a_push_lacking_a_later_sublist_is_refused_naming_it() {
        with_peers(|peers| async move {
            let (top, sublists, _) = list_of_lists(&peers, 0).await;
            let revision = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming("lists.bin", top, 3 * SUBLIST)],
            )
            .await;
            peers.assert_decided_by(revision, sublists[1]).await;
        })
        .await;
    }

    /// A push of a file whose content is a list of lists lacking a leaf of the second sublist is
    /// refused naming that leaf.
    #[tokio::test]
    async fn a_push_lacking_a_leaf_under_a_later_sublist_is_refused_naming_it() {
        with_peers(|peers| async move {
            let (top, _, second) = list_of_lists(&peers, 0).await;
            let revision = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming("lists.bin", top, 3 * SUBLIST)],
            )
            .await;
            peers.assert_decided_by(revision, second[1]).await;
        })
        .await;
    }

    /// A push of an edit of a file whose content the server holds but for one new leaf, the new
    /// list held too, is refused naming that leaf: the content the server holds is answered
    /// durable by a store durable throughout, and the leaf it lacks is still asked for.
    #[tokio::test]
    async fn a_push_lacking_one_new_leaf_of_content_the_server_holds_is_refused_naming_it() {
        with_peers(|peers| async move {
            let leaves = peers.leaves(0, 12).await;
            let before = peers.list_of(&leaves, 0).await;
            let parent = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming("edited.bin", before, 12 * LEAF_SIZE)],
            )
            .await;
            peers.push_whole(parent).await;
            let mut edited = leaves.clone();
            edited[7] = peers.leaf(100).await;
            let after = peers.list_of(&edited, 0).await;
            let revision = commit_files(
                &peers.client,
                peers.branch,
                parent,
                &[Change::Write("edited.bin", after, 12 * LEAF_SIZE)],
            )
            .await;
            peers
                .assert_decided_by(revision, Address::zero_context_hash(edited[7]))
                .await;
        })
        .await;
    }

    /// A push adding a file two directories deep, lacking a leaf of its content, is refused
    /// naming that leaf.
    #[tokio::test]
    async fn a_push_lacking_a_leaf_of_a_file_in_new_nested_directories_is_refused_naming_it() {
        with_peers(|peers| async move {
            let leaves = peers.leaves(0, 3).await;
            let content = peers.list_of(&leaves, 0).await;
            let revision = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::AddNaming(
                    "outer/inner/file.bin",
                    content,
                    3 * LEAF_SIZE,
                )],
            )
            .await;
            peers
                .assert_decided_by(revision, Address::zero_context_hash(leaves[2]))
                .await;
        })
        .await;
    }

    /// A push moving a file to another directory and changing its content, stored under the
    /// file's context as a write stores it, lacking a leaf of the new content, is refused naming
    /// that leaf.
    #[tokio::test]
    async fn a_push_moving_and_changing_a_file_lacking_a_new_leaf_is_refused_naming_it() {
        with_peers(|peers| async move {
            let parent = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::Add("from/file.txt"), Change::Add("to/kept.txt")],
            )
            .await;
            peers.push_whole(parent).await;
            let file = Context::from(uuid::Uuid::from_u64_pair(
                lore_storage::hash::hash_string("from/file.txt"),
                0,
            ));
            let (content, leaves) = peers.list_in(file, 0, 3).await;
            let revision = commit_files(
                &peers.client,
                peers.branch,
                parent,
                &[
                    Change::Move("from/file.txt", "to/file.txt"),
                    Change::Write("to/file.txt", content, 3 * LEAF_SIZE),
                ],
            )
            .await;
            peers.assert_decided_by(revision, leaves[1]).await;
        })
        .await;
    }

    /// A push of a merge whose second parent's line adds a file lacking a leaf of its content is
    /// refused naming that leaf.
    #[tokio::test]
    async fn a_push_of_a_merge_bringing_a_file_lacking_a_leaf_is_refused_naming_it() {
        with_peers(|peers| async move {
            let parent = commit_files(
                &peers.client,
                peers.branch,
                Hash::default(),
                &[Change::Add("ours.txt")],
            )
            .await;
            peers.push_whole(parent).await;
            let leaves = peers.leaves(0, 3).await;
            let content = peers.list_of(&leaves, 0).await;
            let theirs = Change::AddNaming("theirs.bin", content, 3 * LEAF_SIZE);
            let other = commit_unpushed(&peers.client, peers.branch, parent, &[theirs]).await;
            let merge = commit_merge(&peers.client, peers.branch, parent, other, &[theirs]).await;
            peers
                .assert_decided_by(merge, Address::zero_context_hash(leaves[1]))
                .await;
        })
        .await;
    }

    /// A first revision holding one file whose file metadata blob is `metadata`.
    async fn serialize_revision_with_file_metadata(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        metadata: Hash,
    ) -> Arc<State> {
        let state = new_revision(repository, branch, Hash::default(), Hash::default(), 1).await;
        let node = state
            .node_add(
                repository.clone(),
                ROOT_NODE,
                Node {
                    flags: NodeFlags::File.bits(),
                    name_hash: lore_storage::hash::hash_string("described.txt"),
                    ..Default::default()
                },
                "described.txt",
            )
            .await
            .expect("node_add");
        let metadata_node = lore_revision::node::node_to_file_metadata(node);
        let block_index = lore_revision::node::NodeFileMetadataBlock::index(metadata_node);
        let block = state
            .block_file_metadata(repository.clone(), block_index)
            .await
            .expect("Failed to read the file metadata block");
        block
            .write()
            .node(lore_revision::node::NodeFileMetadata::index(metadata_node))
            .metadata = metadata;
        block.write().mark_dirty();
        state.block_file_metadata_modified(block, block_index);
        state.mark_dirty();
        state
            .serialize(repository.clone(), &get_write_token())
            .await
            .expect("serialize state");
        state
    }

    /// A file metadata blob stored in `repository` whose one value is `value`.
    async fn file_metadata_naming(repository: &Arc<RepositoryContext>, value: Address) -> Hash {
        let mut metadata = lore_revision::metadata::Metadata::new();
        metadata
            .set_address("value", value)
            .expect("set the metadata value");
        metadata
            .serialize(repository.clone())
            .await
            .expect("serialize the metadata")
    }

    /// A push of a file whose file metadata blob the server lacks is refused naming the blob.
    #[tokio::test]
    async fn a_push_lacking_a_file_metadata_blob_is_refused_naming_it() {
        with_peers(|peers| async move {
            let value = Address::zero_context_hash(peers.leaf(1).await);
            let metadata = file_metadata_naming(&peers.client, value).await;
            let state =
                serialize_revision_with_file_metadata(&peers.client, peers.branch, metadata).await;
            peers
                .assert_decided_by(state.revision(), Address::zero_context_hash(metadata))
                .await;
        })
        .await;
    }

    /// A push of a file whose file metadata blob names a payload the server lacks is refused
    /// naming the payload.
    #[tokio::test]
    async fn a_push_lacking_a_payload_file_metadata_names_is_refused_naming_it() {
        with_peers(|peers| async move {
            let value = Address::zero_context_hash(peers.leaf(1).await);
            let metadata = file_metadata_naming(&peers.client, value).await;
            let state =
                serialize_revision_with_file_metadata(&peers.client, peers.branch, metadata).await;
            peers.assert_decided_by(state.revision(), value).await;
        })
        .await;
    }

    /// A push of a revision whose node block the server lacks, though it holds the list of the
    /// blocks, is refused naming the block.
    #[tokio::test]
    async fn a_push_lacking_a_node_block_is_refused_naming_it() {
        with_peers(|peers| async move {
            let state = serialize_revision_with_a_file(&peers.client, peers.branch).await;
            let (blocks, _) = state
                .block_address_lists(peers.client.clone())
                .await
                .expect("the block lists");
            let block = blocks.as_type_slice::<Hash>()[0];
            peers
                .assert_decided_by(state.revision(), Address::zero_context_hash(block))
                .await;
        })
        .await;
    }

    /// A push of a revision whose name table the server lacks, though it holds the block naming
    /// it, is refused naming the name table.
    #[tokio::test]
    async fn a_push_lacking_a_name_table_is_refused_naming_it() {
        with_peers(|peers| async move {
            let state = serialize_revision_with_a_file(&peers.client, peers.branch).await;
            let names = state
                .block(peers.client.clone(), 0)
                .await
                .expect("the node block")
                .name_table_hash();
            peers
                .assert_decided_by(state.revision(), Address::zero_context_hash(names))
                .await;
        })
        .await;
    }
}

mod cancelled_push {
    use std::path::Path;

    use lore_base::cancellation::test_util::Sweep;
    use lore_base::cancellation::test_util::end_sweep;
    use lore_base::cancellation::test_util::start_sweep;
    use lore_base::cancellation::test_util::start_sweep_at;
    use lore_revision::commit::test_util::count_second_parent_diffs_in;
    use lore_revision::commit::test_util::second_parent_diffs;
    use lore_revision::commit::test_util::second_parent_diffs_stopped;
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

            let (result, steps) = push_stepped(
                &repository,
                branch,
                divergent.revision(),
                |step, cancellation| {
                    if step == PushStep::MergeDiffed {
                        cancellation.cancel();
                    }
                },
            )
            .await;
            assert_eq!(
                steps,
                [PushStep::MergeDiffed],
                "the push stops before the merge"
            );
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

    /// Commits `dir/a.txt` on a new branch, then, as the branch's latest revision, deletes it and
    /// adds it again at `dir/z.txt` after a new file, `dir/y.txt`. Answers the branch and an edit of
    /// `dir/a.txt` committed on the first revision and not pushed.
    async fn an_edit_of_a_file_the_latest_readded_elsewhere(
        repository: &Arc<RepositoryContext>,
    ) -> (BranchId, Hash) {
        let branch = create_test_branch(repository).await;
        let first = commit_files(
            repository,
            branch,
            Hash::default(),
            &[Change::Add("dir/a.txt")],
        )
        .await;
        let file = file_at(repository, first, "dir/a.txt").await;
        let deleted = commit_files(repository, branch, first, &[Change::Delete("dir/a.txt")]).await;
        commit_files(
            repository,
            branch,
            deleted,
            &[
                Change::Add("dir/y.txt"),
                Change::AddNaming("dir/z.txt", file.address, file.size),
            ],
        )
        .await;
        let pushed = commit_unpushed(
            repository,
            branch,
            first,
            &[edit_of(repository, "dir/a.txt", file.address.context, b"edited").await],
        )
        .await;
        (branch, pushed)
    }

    /// A change of the file at `path`, whose file ID is `context`, to `content`, written to the
    /// store.
    async fn edit_of(
        repository: &Arc<RepositoryContext>,
        path: &'static str,
        context: Context,
        content: &'static [u8],
    ) -> Change {
        let edit = lore_revision::immutable::write(
            repository.clone(),
            context,
            bytes::Bytes::from_static(content),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("write the edit");
        Change::Write(path, edit, content.len() as u64)
    }

    /// A branch whose latest revision edits `dir/b.txt` of its first, and a revision on that first,
    /// not pushed, that edits `dir/a.txt`. A push of it merges, and each file either side changed
    /// holds one node ID on both, so the merge's history weave runs no diff. Answers the branch and
    /// the revision not pushed.
    async fn an_edit_beside_an_edit_of_the_latest(
        repository: &Arc<RepositoryContext>,
    ) -> (BranchId, Hash) {
        let branch = create_test_branch(repository).await;
        let first = commit_files(
            repository,
            branch,
            Hash::default(),
            &[Change::Add("dir/a.txt"), Change::Add("dir/b.txt")],
        )
        .await;
        let mut edits = Vec::new();
        for (path, content) in [("dir/a.txt", b"edited a"), ("dir/b.txt", b"edited b")] {
            let context = file_at(repository, first, path).await.address.context;
            edits.push(edit_of(repository, path, context, content).await);
        }
        let Some(edit_of_b) = edits.pop() else {
            unreachable!("an edit of each file");
        };
        commit_files(repository, branch, first, &[edit_of_b]).await;
        let pushed = commit_unpushed(repository, branch, first, &edits).await;
        (branch, pushed)
    }

    /// The file at `path` in `revision`.
    async fn file_at(repository: &Arc<RepositoryContext>, revision: Hash, path: &str) -> Node {
        let state = State::deserialize(repository.clone(), revision)
            .await
            .expect("load the revision");
        let node = node_at(repository, &state, path).await;
        state
            .node(repository.clone(), node)
            .await
            .expect("read the file")
    }

    /// Pushes `revision` to `branch` with a fast-forward merge, as a request over whose cancellation
    /// the sweep `sweep` starts once the merge is diffed. Answers the push's result, the sweep,
    /// ended, and the steps the push reached.
    async fn push_swept_once_merge_diffed(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
        sweep: impl FnOnce(&Cancellation) -> Arc<Sweep>,
    ) -> (Result<PushResult, tonic::Status>, Arc<Sweep>, Vec<PushStep>) {
        let mut sweep = Some(sweep);
        let mut started = None;
        let (result, steps) = push_stepped(repository, branch, revision, |step, cancellation| {
            if step == PushStep::MergeDiffed
                && let Some(sweep) = sweep.take()
            {
                started = Some(sweep(cancellation));
            }
        })
        .await;
        let sweep = started.expect("the push diffs the merge");
        end_sweep(&sweep);
        (result, sweep, steps)
    }

    /// Pushes `revision` to `branch` with a fast-forward merge, as a request whose cancellation
    /// `drive` is given at each step the push reaches, in order; the push goes on from the step
    /// once `drive` returns. Answers the push's result and the steps it reached.
    async fn push_stepped(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        revision: Hash,
        mut drive: impl FnMut(PushStep, &Cancellation),
    ) -> (Result<PushResult, tonic::Status>, Vec<PushStep>) {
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
                    revision,
                    crate::util::test_support::PUSH_ANY,
                    false,
                    true,
                    DEFAULT_HISTORY_STEP_SIZE,
                    RevisionListAcceleration::default(),
                    &mut report,
                ),
            ),
        );
        let stepping = async {
            let mut steps = Vec::new();
            while let Some(step) = reached.recv().await {
                drive(step, &cancellation);
                steps.push(step);
                resume.notify_one();
            }
            steps
        };
        tokio::join!(pushing, stepping)
    }

    /// A push whose fast-forward merge edits a file the pushed revision holds at neither its path
    /// nor its node ID records the pushed edit on the file, which one diff of the merge against the
    /// pushed revision finds, stopping there. Cancelled at the check of that diff, which follows
    /// the push's last check before it applies the merge, it answers `CANCELLED` and leaves the
    /// latest revision where it was.
    #[tokio::test]
    async fn a_push_cancelled_in_the_diff_of_its_merges_history_weave_answers_cancelled() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = || {
                Arc::new(RepositoryContext::new_server_context(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    random::<RepositoryId>(),
                    lore_revision::state::allow_all_repositories(),
                ))
            };

            let counted = repository();
            count_second_parent_diffs_in(counted.id);
            let (branch, pushed) = an_edit_of_a_file_the_latest_readded_elsewhere(&counted).await;
            let (result, counting, _) =
                push_swept_once_merge_diffed(&counted, branch, pushed, |cancellation| {
                    start_sweep(cancellation, 0)
                })
                .await;
            let merged = result.expect("the push merges");
            assert_eq!(merged.outcome, HeadOutcome::FastForwardMerged);
            assert_eq!(
                second_parent_diffs(counted.id),
                1,
                "the weave diffs the merge against the pushed revision"
            );
            assert_eq!(
                second_parent_diffs_stopped(counted.id),
                1,
                "the diff stops once it found the file on both sides"
            );
            assert_eq!(
                super::push::history_of(&counted, merged.revision, "dir/z.txt").await[1],
                pushed,
                "the merge records the pushed edit on the file the latest added again"
            );
            assert!(
                super::push::history_of(&counted, merged.revision, "dir/y.txt").await[1].is_zero(),
                "the merge records no second-parent history on the file the latest added beside it"
            );
            let site = counting
                .sites()
                .into_iter()
                .find(|site| Path::new(site.file()).ends_with("lore-revision/src/state/diff.rs"))
                .expect("the weave's diff checks for a cancel");

            let cancelled = repository();
            count_second_parent_diffs_in(cancelled.id);
            let (branch, pushed) = an_edit_of_a_file_the_latest_readded_elsewhere(&cancelled).await;
            let latest = branch::load_latest(cancelled.clone(), branch)
                .await
                .expect("the branch has a latest revision");
            let (result, sweep, steps) =
                push_swept_once_merge_diffed(&cancelled, branch, pushed, |cancellation| {
                    start_sweep_at(cancellation, site)
                })
                .await;
            assert_eq!(sweep.stopped_at(), Some(site));
            assert_eq!(
                steps,
                [PushStep::MergeDiffed],
                "the push stops in the weave, before it writes the merge"
            );
            assert_eq!(second_parent_diffs(cancelled.id), 1);
            let Err(status) = result else {
                panic!("a push cancelled in its merge's history weave stops");
            };
            assert_eq!(status.code(), Code::Cancelled, "{status:?}");
            assert_eq!(
                branch::load_latest(cancelled.clone(), branch)
                    .await
                    .expect("the branch has a latest revision"),
                latest,
                "no merge is stored"
            );
        }))
        .await;
    }

    /// A push whose fast-forward merge needs no diff in its history weave, as each file either side
    /// changed holds one node ID on both, cancelled at the last place the weave checks for a cancel
    /// before a change it records, answers `CANCELLED` and leaves the latest revision where it was.
    #[tokio::test]
    async fn a_push_cancelled_in_the_weave_of_a_merge_that_runs_no_diff_answers_cancelled() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = || {
                Arc::new(RepositoryContext::new_server_context(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    random::<RepositoryId>(),
                    lore_revision::state::allow_all_repositories(),
                ))
            };

            let counted = repository();
            count_second_parent_diffs_in(counted.id);
            let (branch, pushed) = an_edit_beside_an_edit_of_the_latest(&counted).await;
            let (result, counting, _) =
                push_swept_once_merge_diffed(&counted, branch, pushed, |cancellation| {
                    start_sweep(cancellation, 0)
                })
                .await;
            let merged = result.expect("the push merges");
            assert_eq!(merged.outcome, HeadOutcome::FastForwardMerged);
            assert_eq!(
                file_at(&counted, merged.revision, "dir/a.txt")
                    .await
                    .address,
                file_at(&counted, pushed, "dir/a.txt").await.address,
                "the merge holds the pushed edit"
            );
            assert_eq!(second_parent_diffs(counted.id), 0, "the weave runs no diff");
            let sites = counting.sites();
            let site = *sites
                .iter()
                .rfind(|site| Path::new(site.file()).ends_with("lore-revision/src/commit.rs"))
                .unwrap_or_else(|| panic!("the weave checks for a cancel: {sites:?}"));

            let cancelled = repository();
            count_second_parent_diffs_in(cancelled.id);
            let (branch, pushed) = an_edit_beside_an_edit_of_the_latest(&cancelled).await;
            let latest = branch::load_latest(cancelled.clone(), branch)
                .await
                .expect("the branch has a latest revision");
            let (result, sweep, steps) =
                push_swept_once_merge_diffed(&cancelled, branch, pushed, |cancellation| {
                    start_sweep_at(cancellation, site)
                })
                .await;
            assert_eq!(sweep.stopped_at(), Some(site));
            assert_eq!(
                steps,
                [PushStep::MergeDiffed],
                "the push stops in the weave, before it writes the merge"
            );
            assert_eq!(second_parent_diffs(cancelled.id), 0);
            let Err(status) = result else {
                panic!("a push cancelled in its merge's history weave stops");
            };
            assert_eq!(status.code(), Code::Cancelled, "{status:?}");
            assert_eq!(
                branch::load_latest(cancelled.clone(), branch)
                    .await
                    .expect("the branch has a latest revision"),
                latest,
                "no merge is stored"
            );
        }))
        .await;
    }

    /// A push whose fast-forward merge is cancelled once the merge revision is written, after the
    /// last check of its history weave, answers `CANCELLED` and leaves the latest revision where it
    /// was: the merge it wrote is never stored as the latest.
    #[tokio::test]
    async fn a_push_cancelled_once_its_merge_is_written_stores_no_merge() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                lore_revision::state::allow_all_repositories(),
            ));
            let (branch, pushed) = an_edit_beside_an_edit_of_the_latest(&repository).await;
            let latest = branch::load_latest(repository.clone(), branch)
                .await
                .expect("the branch has a latest revision");

            let (result, steps) =
                push_stepped(&repository, branch, pushed, |step, cancellation| {
                    if step == PushStep::MergeWritten {
                        cancellation.cancel();
                    }
                })
                .await;
            assert_eq!(steps, [PushStep::MergeDiffed, PushStep::MergeWritten]);
            let Err(status) = result else {
                panic!("a push cancelled once its merge is written stops");
            };
            assert_eq!(status.code(), Code::Cancelled, "{status:?}");
            assert_eq!(
                branch::load_latest(repository.clone(), branch)
                    .await
                    .expect("the branch has a latest revision"),
                latest,
                "no merge is stored"
            );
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

    /// A revision on `parent`, merging `other` where it is not zero, adding the file `name` to
    /// `directory`, the root where empty, which takes a new address, as a client built from other
    /// code can store it: no commit checks it.
    async fn forged_adding(
        repository: &Arc<RepositoryContext>,
        (parent, other): (Hash, Hash),
        directory: &str,
        name: &str,
    ) -> Hash {
        let state = State::deserialize(repository.clone(), parent)
            .await
            .expect("load the parent");
        state.set_parent_self(parent);
        if !other.is_zero() {
            state.set_parent_other(other);
        }
        state.set_revision_number(state.revision_number() + 1);
        let directory = if directory.is_empty() {
            ROOT_NODE
        } else {
            let node = node_at(repository, &state, directory).await;
            let block = state
                .block(
                    repository.clone(),
                    lore_revision::node::NodeBlock::index(node),
                )
                .await
                .expect("the directory's block");
            state.node_edit_for_tests(&block, node, |held| held.address.hash = parent);
            node
        };
        state
            .node_add(
                repository.clone(),
                directory,
                Node {
                    flags: NodeFlags::File.bits(),
                    name_hash: lore_storage::hash::hash_string(name),
                    ..Default::default()
                },
                name,
            )
            .await
            .expect("add the file");
        state
            .serialize(repository.clone(), &get_write_token())
            .await
            .expect("serialize the revision")
    }

    /// A push of a revision adding a file whose name differs only in case from one the latest
    /// holds in the same directory, at the root or below it, fails as an invalid argument and
    /// leaves the latest where it was.
    #[tokio::test]
    async fn a_push_adding_a_name_differing_only_in_case_fails() {
        for (held, directory, added) in [("a.txt", "", "A.TXT"), ("d/a.txt", "d", "A.txt")] {
            with_branch(|repository, branch| async move {
                let base =
                    commit_files(&repository, branch, Hash::default(), &[Change::Add(held)]).await;
                let next =
                    forged_adding(&repository, (base, Hash::default()), directory, added).await;
                let status = push_refused(&repository, branch, next).await;
                assert_eq!(status.code(), Code::InvalidArgument, "{added}");
                assert_eq!(latest(&repository, branch).await, base, "{added}");
            })
            .await;
        }
    }

    /// The latest holds `d/a.txt` and `d/A.TXT`, stored before the check: a push leaving `d` as it
    /// is succeeds, one adding a file to `d` fails as an invalid argument, and one deleting one of
    /// the two succeeds.
    #[tokio::test]
    async fn a_pair_differing_only_in_case_blocks_only_a_push_changing_its_directory() {
        with_branch(|repository, branch| async move {
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("d/a.txt")],
            )
            .await;
            let pair = forged_adding(&repository, (base, Hash::default()), "d", "A.TXT").await;
            try_store_latest(repository.clone(), branch, base, pair)
                .await
                .expect("store the latest");
            let beside = commit_unpushed(&repository, branch, pair, &[Change::Add("c.txt")]).await;
            let beside = push_revision(&repository, branch, beside)
                .await
                .expect("a push leaving the directory succeeds")
                .revision;
            let into =
                commit_unpushed(&repository, branch, beside, &[Change::Add("d/b.txt")]).await;
            let status = push_refused(&repository, branch, into).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(latest(&repository, branch).await, beside);
            let resolved =
                commit_unpushed(&repository, branch, beside, &[Change::Delete("d/A.TXT")]).await;
            push_revision(&repository, branch, resolved)
                .await
                .expect("a push leaving one of the two succeeds");
        })
        .await;
    }

    /// A merge is checked against both its parents. With the latest holding `d/a.txt`, a merge
    /// whose other line brings `d/A.TXT` fails as an invalid argument. With the latest holding
    /// both, stored before the check, a merge adding `e.txt` at the root, which leaves `d` as the
    /// latest holds it but not as the other line does, fails so too, while a revision of the same
    /// tree on the latest alone succeeds, and so does that merge on a latest holding no pair.
    #[tokio::test]
    async fn a_merge_bringing_a_pair_differing_only_in_case_fails_against_either_parent() {
        with_branch(|repository, branch| async move {
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("d/a.txt")],
            )
            .await;
            let line = commit_unpushed(&repository, branch, base, &[Change::Add("b.txt")]).await;
            let other = forged_adding(&repository, (base, Hash::default()), "d", "A.TXT").await;
            let merge = forged_adding(&repository, (line, other), "d", "A.TXT").await;
            try_store_latest(repository.clone(), branch, base, line)
                .await
                .expect("store the latest");
            let status = push_refused(&repository, branch, merge).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(latest(&repository, branch).await, line);
        })
        .await;
        with_branch(|repository, branch| async move {
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("d/a.txt")],
            )
            .await;
            let other = commit_unpushed(&repository, branch, base, &[Change::Add("c.txt")]).await;
            let pair = forged_adding(&repository, (base, Hash::default()), "d", "A.TXT").await;
            try_store_latest(repository.clone(), branch, base, pair)
                .await
                .expect("store the latest");
            let merge = revision(&repository, branch, pair, other, &["e.txt"], &[]).await;
            let status = push_refused(&repository, branch, merge).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(latest(&repository, branch).await, pair);
            let linear =
                revision(&repository, branch, pair, Hash::default(), &["e.txt"], &[]).await;
            push_revision(&repository, branch, linear)
                .await
                .expect("a push leaving the directory succeeds");
        })
        .await;
        with_branch(|repository, branch| async move {
            let base = commit_files(
                &repository,
                branch,
                Hash::default(),
                &[Change::Add("d/a.txt")],
            )
            .await;
            let other = commit_unpushed(&repository, branch, base, &[Change::Add("c.txt")]).await;
            let merge = revision(&repository, branch, base, other, &["e.txt"], &[]).await;
            push_revision(&repository, branch, merge)
                .await
                .expect("a merge on a latest holding no pair succeeds");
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
}

/// What the deprecated `urc.rpc` push handler gives the `BranchPush` post-handler.
mod handler {
    use std::future::Future;

    use lore_proto::BranchPushRequest;
    use lore_server::hooks::HookContext;
    use lore_server::hooks::HookDispatcher;
    use lore_server::hooks::HookPoint;
    use lore_server::hooks::context::METADATA_NEW_LATEST;
    use lore_server::hooks::context::METADATA_PREVIOUS_LATEST;
    use lore_telemetry::InstrumentProvider;
    use lore_transport::grpc::REPOSITORY_ID_KEY;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::grpc::push_protected::allow_all;
    use crate::notification::testing::MockNotificationSender;
    use crate::store::test_support::MovingSwapStore;
    use crate::util::hook_recorder::context_recording_dispatcher;
    use crate::util::hook_recorder::next_context;

    struct TestInstrumentProvider;

    impl InstrumentProvider for TestInstrumentProvider {
        fn namespace(&self) -> &'static str {
            "test"
        }
    }

    /// A repository with a branch, and a dispatcher whose post-hook on `BranchPush` records each
    /// context.
    struct Fixture {
        repository: Arc<RepositoryContext>,
        branch: BranchId,
        hook_dispatcher: Arc<HookDispatcher>,
        contexts: UnboundedReceiver<HookContext>,
    }

    /// Runs `test` on a fresh [`Fixture`], under the stores' execution context.
    async fn with_fixture<Fut: Future<Output = ()>>(test: impl FnOnce(Fixture) -> Fut) {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("create stores");
        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                random::<RepositoryId>(),
                allow_all_repositories(),
            ));
            let branch = create_test_branch(&repository).await;
            let (hook_dispatcher, contexts) =
                context_recording_dispatcher(&[HookPoint::BranchPush]);
            test(Fixture {
                repository,
                branch,
                hook_dispatcher,
                contexts,
            })
            .await;
        }))
        .await;
    }

    impl Fixture {
        /// This fixture uses a store that simulates a concurrent push. When a push first tries to
        /// replace `from`, the store moves the branch's latest from `from` to `to`.
        fn moving_latest(self, from: Hash, to: Hash) -> Self {
            let repository = Arc::new(RepositoryContext::new_server_context(
                self.repository.immutable_store.clone(),
                MovingSwapStore::wrapping(self.repository.mutable_store.clone(), from, to),
                self.repository.id,
                allow_all_repositories(),
            ));
            Self { repository, ..self }
        }

        async fn revision(&self, parent_self: Hash, parent_other: Hash, number: u64) -> Hash {
            serialize_revision(
                &self.repository,
                self.branch,
                parent_self,
                parent_other,
                number,
            )
            .await
            .revision()
        }

        /// Pushes `revision` to the branch through the handler, and returns the context the
        /// post-hook saw.
        async fn push(
            &mut self,
            revision: Hash,
            force: bool,
            fast_forward_merge: bool,
        ) -> HookContext {
            let mut request = Request::new(BranchPushRequest {
                branch: self.branch.into(),
                revision: revision.into(),
                force,
                fast_forward_merge,
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(self.repository.id.data()),
            );
            request
                .metadata_mut()
                .insert("user-agent", MetadataValue::from_static("lore-test/1.0"));
            let mut notification = MockNotificationSender::new();
            notification
                .expect_branch_pushed()
                .returning(|_, _, _, _, _| ());
            let response = handler(
                request,
                allow_all(),
                self.repository.immutable_store.clone(),
                None,
                self.repository.mutable_store.clone(),
                Arc::new(notification),
                &self.hook_dispatcher,
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
                DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
                &TestInstrumentProvider,
            )
            .await
            .expect("push should answer");
            assert!(response.into_inner().success, "push should succeed");
            next_context(&mut self.contexts).await
        }
    }

    /// The previous and new latest a context carries.
    fn latest(ctx: &HookContext) -> (Option<String>, Option<String>) {
        (
            ctx.get_metadata(METADATA_PREVIOUS_LATEST)
                .map(str::to_string),
            ctx.get_metadata(METADATA_NEW_LATEST).map(str::to_string),
        )
    }

    #[tokio::test]
    async fn a_push_that_creates_the_branch_has_a_zero_previous_latest() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;

            let ctx = fixture.push(r1, false, false).await;

            assert_eq!(
                latest(&ctx),
                (Some(Hash::default().to_string()), Some(r1.to_string()))
            );
            assert_eq!(ctx.revision(), Some(r1));
            assert_eq!(ctx.user_agent(), Some("lore-test/1.0"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_plain_push_replaces_the_previous_latest_with_the_pushed_revision() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;
            fixture.push(r1, false, false).await;
            let r2 = fixture.revision(r1, Hash::default(), 2).await;

            let ctx = fixture.push(r2, false, false).await;

            assert_eq!(latest(&ctx), (Some(r1.to_string()), Some(r2.to_string())));
            assert_eq!(ctx.revision_number(), Some(2));
        })
        .await;
    }

    #[tokio::test]
    async fn a_push_of_the_latest_leaves_it_in_place() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;
            fixture.push(r1, false, false).await;

            let ctx = fixture.push(r1, false, false).await;

            assert_eq!(latest(&ctx), (Some(r1.to_string()), Some(r1.to_string())));
        })
        .await;
    }

    #[tokio::test]
    async fn a_push_that_finds_the_latest_moved_replaces_the_latest_it_moved_to() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;
            fixture.push(r1, false, false).await;
            let moved_to = fixture.revision(r1, Hash::default(), 2).await;
            let sibling = fixture.revision(r1, r1, 2).await;
            let mut fixture = fixture.moving_latest(r1, moved_to);

            let ctx = fixture.push(sibling, true, false).await;

            assert_eq!(
                latest(&ctx),
                (Some(moved_to.to_string()), Some(sibling.to_string()))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_forced_push_replaces_a_latest_it_does_not_descend_from() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;
            fixture.push(r1, false, false).await;
            let r2 = fixture.revision(r1, Hash::default(), 2).await;
            fixture.push(r2, false, false).await;
            let sibling = fixture.revision(r1, r1, 2).await;

            let ctx = fixture.push(sibling, true, false).await;

            assert_eq!(
                latest(&ctx),
                (Some(r2.to_string()), Some(sibling.to_string()))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_fast_forward_merge_has_the_merge_revision_as_new_latest() {
        with_fixture(async |mut fixture| {
            let r1 = fixture.revision(Hash::default(), Hash::default(), 1).await;
            fixture.push(r1, false, false).await;
            let r2 = fixture.revision(r1, Hash::default(), 2).await;
            fixture.push(r2, false, false).await;
            let divergent = fixture.revision(r1, r1, 2).await;

            let ctx = fixture.push(divergent, false, true).await;

            let merged = branch::load_latest_local(fixture.repository.clone(), fixture.branch)
                .await
                .expect("the branch should have a latest");
            assert_ne!(merged, divergent);
            assert_eq!(
                latest(&ctx),
                (Some(r2.to_string()), Some(merged.to_string()))
            );
            assert_eq!(ctx.revision(), Some(divergent));
        })
        .await;
    }
}
