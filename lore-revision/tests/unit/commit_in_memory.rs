// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;

use in_memory::add;
use in_memory::branch_id;
use in_memory::commit;
use in_memory::directory;
use in_memory::file;
use in_memory::link_node;
use in_memory::metadata_on;
use in_memory::revision_state;
use in_memory::token;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_base::types::Address;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::commit::commit_in_memory_revision;
use lore_revision::commit::resolve_commit_branch;
use lore_revision::link::LinkFlags;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::CREATED_BY;
use lore_revision::metadata::Metadata;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Collection;
use lore_revision::state::Ext;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_revision::state::StateNodeChildrenIterator;
use lore_revision::state::collect_fragments;
use lore_revision::util::request_tracker::StoreRequestTracker;
use lore_storage::StoreError;
use lore_storage::hash::hash_string;
use lore_storage::local::immutable_store::LocalImmutableStore;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_transport::test_util::MemoryPeer;

use crate::helper::*;
use crate::paged_remote::PagedRemote;
use crate::paged_remote::client_stores;
use crate::paged_remote::uploading_client_on;

/// A path-less context, as the memory-based revision tree handle builds, so the
/// primitive is exercised against the shape it actually runs on.
async fn test_repository(
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Arc<RepositoryContext> {
    let immutable_store = LocalImmutableStore::new(
        None,
        lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
    )
    .await
    .expect("Failed to create store");
    in_memory::repository(immutable_store, mutable_store)
}

/// The directory is checked apart from the file: its flags are cleared by
/// `rehash_directory`, not by the freeze walk, which only reaches files and
/// links.
#[tokio::test]
async fn commit_in_memory_revision_publishes_the_tree_and_advances_the_tip() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("dir"),
                "dir",
            )
            .await;
            add(&state, repository.clone(), dir, file("a.bin"), "a.bin").await;

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("committing the initial revision must succeed");

            assert!(!revision.is_zero(), "the commit must produce a revision");
            assert_eq!(
                branch::load_latest(repository.clone(), branch)
                    .await
                    .expect("the branch tip must read back"),
                revision,
                "the branch tip must advance to the new revision"
            );

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the committed revision must deserialize");
            let link = published
                .find_node_link(repository.clone(), "dir/a.bin")
                .await
                .expect("the committed tree must hold the file");
            let node = published
                .node(repository.clone(), link.node)
                .await
                .expect("the node must read back");
            assert!(
                !node.is_dirty_or_staged(),
                "a committed node must carry no change flags, got 0x{:x}",
                node.flags
            );

            let committed_dir = published
                .node(repository, dir)
                .await
                .expect("the directory must read back");
            assert!(
                !committed_dir.is_dirty_or_staged(),
                "a committed directory must carry no change flags, got 0x{:x}",
                committed_dir.flags
            );
        }))
        .await
        .expect("Task failed");
}

/// `first`, holding a file and the directory `inner`, beside `second`: the freeze must reach
/// all three. A directory it skipped would leave its file staged, which the commit refuses.
#[tokio::test]
async fn commit_in_memory_revision_freezes_every_directory_of_a_nested_tree() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let first = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("first"),
                "first",
            )
            .await;
            add(&state, repository.clone(), first, file("a.bin"), "a.bin").await;
            let inner = add(
                &state,
                repository.clone(),
                first,
                directory("inner"),
                "inner",
            )
            .await;
            add(&state, repository.clone(), inner, file("b.bin"), "b.bin").await;
            let second = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("second"),
                "second",
            )
            .await;
            add(&state, repository.clone(), second, file("c.bin"), "c.bin").await;

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("a nested tree must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the committed revision must deserialize");
            for path in ["first/a.bin", "first/inner/b.bin", "second/c.bin"] {
                let link = published
                    .find_node_link(repository.clone(), path)
                    .await
                    .unwrap_or_else(|err| panic!("the committed tree must hold {path}: {err:?}"));
                let node = published
                    .node(repository.clone(), link.node)
                    .await
                    .expect("the node must read back");
                assert!(
                    !node.is_dirty_or_staged(),
                    "{path} must carry no change flags, got 0x{:x}",
                    node.flags
                );
            }
        }))
        .await
        .expect("Task failed");
}

/// The freeze treats a staged link exactly like a file — there is nothing to
/// fragment and no subtree of its own to walk, since that lives in the linked
/// repository. What has to survive is its identity as a link: the address is the
/// target `(revision, repository)` and `child` is the target node, which is why
/// the walk does not zero `child` the way `commit_file` does for a file.
#[tokio::test]
async fn commit_in_memory_revision_keeps_a_link_pointing_at_its_target() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();

            let target_revision = Hash::from_u64(0xabcd);
            let target_repository = Context::from(uuid::Uuid::now_v7());
            let target_node: NodeID = 7;
            let link = Node {
                flags: NodeFlags::Link.bits(),
                mode: 0o755,
                name_hash: hash_string("vendor"),
                child: target_node,
                address: Address {
                    hash: target_revision,
                    context: target_repository,
                },
                ..Default::default()
            };
            let link_id = add(&state, repository.clone(), ROOT_NODE, link, "vendor").await;

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("a revision holding a link must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the committed revision must deserialize");
            let committed = published
                .node(repository, link_id)
                .await
                .expect("the link must read back");
            assert!(committed.is_link(), "it must still be a link");
            assert!(
                !committed.is_dirty_or_staged(),
                "a committed link must carry no change flags, got 0x{:x}",
                committed.flags
            );
            assert_eq!(
                committed.address.hash, target_revision,
                "the link must still address its target revision"
            );
            assert_eq!(
                committed.address.context, target_repository,
                "the link must still address its target repository"
            );
            assert_eq!(
                committed.child, target_node,
                "the link must still point at its target node"
            );
        }))
        .await
        .expect("Task failed");
}

/// Node ids are allocated sequentially, so anything under `BLOCK_NODE_COUNT` sits
/// entirely in block zero and never crosses a boundary — which is where the
/// per-block work a commit does (a serialize task per dirty block, the discard
/// list, the delta buffer) could go wrong without any smaller test noticing.
/// The last id allocated is in the highest block, so reading it back is what
/// proves the block beyond the first was serialized and reloaded.
#[tokio::test]
async fn commit_in_memory_revision_publishes_more_nodes_than_one_block_holds() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();

            let count = BLOCK_NODE_COUNT * 3;
            let mut last = ROOT_NODE;
            for index in 0..count {
                let name = format!("file-{index}.bin");
                last = add(&state, repository.clone(), ROOT_NODE, file(&name), &name).await;
            }

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("a tree spanning several blocks must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the committed revision must deserialize");

            let mut children =
                StateNodeChildrenIterator::new(published.clone(), repository.clone(), ROOT_NODE)
                    .await
                    .expect("the published root must iterate");
            let mut published_count = 0usize;
            while let Some((_node_id, node)) = children.next().await.expect("the chain must walk") {
                assert!(
                    !node.is_dirty_or_staged(),
                    "every committed node must be clean, got 0x{:x}",
                    node.flags
                );
                published_count += 1;
            }
            assert_eq!(
                published_count, count,
                "every added node must survive the commit"
            );

            let tail = published
                .node(repository, last)
                .await
                .expect("a node in the last block must read back");
            assert_eq!(
                tail.name_hash,
                hash_string(&format!("file-{}.bin", count - 1))
            );
        }))
        .await
        .expect("Task failed");
}

/// A handle nobody edited has nothing to publish, and the error is the one the
/// working-tree commit returns for an empty staged set.
#[tokio::test]
async fn commit_in_memory_revision_rejects_a_state_with_no_edits() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();

            let error = commit_in_memory_revision(
                repository,
                &token(),
                State::new(),
                Metadata::new(),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect_err("an unedited handle must not produce a revision");
            assert!(
                error.error.is_nothing_staged(),
                "Expected NothingStaged, got {error}"
            );
            assert!(
                !error.tree_mutated(),
                "a rejection before the freeze must leave the tree alone"
            );
        }))
        .await
        .expect("Task failed");
}

/// Metadata alone is a revision: the caller changed what the revision records
/// even though the tree is identical.
#[tokio::test]
async fn commit_in_memory_revision_publishes_a_metadata_only_revision() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();

            commit_in_memory_revision(
                repository,
                &token(),
                State::new(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("a metadata-only revision must commit");
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn commit_in_memory_revision_returns_branch_advanced_when_the_tip_moved() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            branch::store_latest(
                repository.clone(),
                branch,
                Hash::default(),
                Hash::from_u64(0xfeed),
                branch::BranchLatestStatus::Divergent,
            )
            .await
            .expect("seeding another committer's tip must succeed");

            let error = commit_in_memory_revision(
                repository,
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect_err("a tip that moved must not be overwritten");
            assert!(
                error.error.is_branch_advanced(),
                "Expected BranchAdvanced, got {error}"
            );
            assert!(
                !error.tree_mutated(),
                "a tip collision is caught before any write, so the handle stays usable"
            );
        }))
        .await
        .expect("Task failed");
}

/// A store that refuses the read of the branch's latest revision does not read as a branch with
/// no latest: the commit is rejected with the refusal and the latest stays where it was.
#[tokio::test]
async fn commit_in_memory_revision_rejects_with_the_refusal_when_the_latest_read_is_refused() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let refused = Arc::new(Mutex::new(None::<Hash>));
            let refusing = refused.clone();
            let hooked: Arc<dyn lore_storage::MutableStore> = HookedStore::wrap(
                mutable,
                move |call, key, _key_type| {
                    if call == StoreCall::Load
                        && *refusing.lock().expect("the refused key") == Some(key)
                    {
                        return Err(StoreError::from(NotAuthorized));
                    }
                    Ok(())
                },
                None,
            );
            let repository = test_repository(hooked).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("b.bin"),
                "b.bin",
            )
            .await;
            let latest_key =
                branch::mutable_key(repository.salt(), branch::LATEST, repository.id, branch).0;
            *refused.lock().expect("the refused key") = Some(latest_key);

            let error = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect_err("a refused read of the latest must reject the commit");
            assert!(
                error.error.is_not_authorized(),
                "Expected NotAuthorized, got {error}"
            );
            assert!(
                !error.tree_mutated(),
                "a refused read is caught before any write, so the handle stays usable"
            );

            *refused.lock().expect("the refused key") = None;
            assert_eq!(
                branch::load_latest(repository, branch)
                    .await
                    .expect("the branch latest must read back"),
                first,
                "a rejected commit must leave the branch latest where it was"
            );
        }))
        .await
        .expect("Task failed");
}

/// The freeze is what removes a staged deletion: staging only tags, so a node
/// deleted through the handle has to be gone from the published tree.
#[tokio::test]
async fn commit_in_memory_revision_drops_a_node_staged_for_deletion() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("keep.bin"),
                "keep.bin",
            )
            .await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("go.bin"),
                "go.bin",
            )
            .await;

            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            let going = state
                .find_node_link(repository.clone(), "go.bin")
                .await
                .expect("the file must resolve")
                .node;
            state
                .node_delete(repository.clone(), going)
                .await
                .expect("staging the deletion must succeed");

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("the deletion must commit");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the committed revision must deserialize");
            assert!(
                published
                    .find_node_link(repository.clone(), "go.bin")
                    .await
                    .is_err(),
                "a node staged for deletion must not survive the commit"
            );
            published
                .find_node_link(repository, "keep.bin")
                .await
                .expect("its sibling must survive");
        }))
        .await
        .expect("Task failed");
}

/// A deletion staged over a merge conflict resolved meanwhile keeps the resolution, so the
/// freeze, which refuses an unresolved conflict anywhere, drops the node and commits.
#[tokio::test]
async fn commit_in_memory_revision_drops_a_resolved_conflict_staged_for_deletion() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("go.bin"),
                "go.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            let going = state
                .find_node_link(repository.clone(), "go.bin")
                .await
                .expect("the file must resolve")
                .node;
            state
                .node_mark(
                    &repository,
                    going,
                    Mark::staged(
                        NodeFlags::StagedMergeResolved | NodeFlags::StagedMergeTheirs,
                        true,
                    ),
                )
                .await
                .expect("the resolution");
            state
                .node_delete(repository.clone(), going)
                .await
                .expect("staging the deletion must succeed");

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("the deletion of a resolved conflict must commit");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the committed revision must deserialize");
            assert!(
                published
                    .find_node_link(repository, "go.bin")
                    .await
                    .is_err(),
                "the deleted node must not survive the commit"
            );
        }))
        .await
        .expect("Task failed");
}

/// The delta of a revision committed in memory records the deletion of a node its parent
/// holds, and none of a node added and deleted since, which the parent lacks.
#[tokio::test]
async fn commit_in_memory_revision_records_the_deletions_its_parent_holds() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let going = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("go.bin"),
                "go.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            let added = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("added.bin"),
                "added.bin",
            )
            .await;
            for node in [added, going] {
                state
                    .node_delete(repository.clone(), node)
                    .await
                    .expect("staging the deletion must succeed");
            }

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("the deletions must commit");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the committed revision must deserialize");
            let delta = published
                .delta_block(repository)
                .await
                .expect("the delta must read back")
                .to_aligned::<NodeDelta>();
            let deleted: Vec<NodeID> = delta
                .as_type_slice::<NodeDelta>()
                .iter()
                .filter(|entry| entry.action == FileAction::Delete as u16)
                .map(|entry| entry.node)
                .collect();
            assert_eq!(deleted, [going], "only the parent's node is recorded");
        }))
        .await
        .expect("Task failed");
}

/// The delta of a revision committed in memory records each node below a deleted directory as
/// deleted, though only the directory carries the deletion's mark: the commit records each
/// node it discards as deleted, whatever its own marks. A deletion marking only the directory
/// comes from the state-level deletion; staging, a merge and the C API mark each node below.
#[tokio::test]
async fn commit_in_memory_revision_records_each_node_below_a_deleted_directory_as_deleted() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let going = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("going"),
                "going",
            )
            .await;
            let inner = add(&state, repository.clone(), going, directory("in"), "in").await;
            let below = add(&state, repository.clone(), inner, file("b.bin"), "b.bin").await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("k.bin"),
                "k.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            state
                .node_delete(repository.clone(), going)
                .await
                .expect("staging the deletion must succeed");
            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("the deletion must commit");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the committed revision must deserialize");
            let delta = published
                .delta_block(repository)
                .await
                .expect("the delta must read back")
                .to_aligned::<NodeDelta>();
            let mut recorded: Vec<(NodeID, u16)> = delta
                .as_type_slice::<NodeDelta>()
                .iter()
                .map(|entry| (entry.node, entry.action))
                .collect();
            recorded.sort_unstable();
            let delete = FileAction::Delete as u16;
            let mut expected = vec![(going, delete), (inner, delete), (below, delete)];
            expected.sort_unstable();
            assert_eq!(recorded, expected, "each removed node is recorded deleted");
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn commit_in_memory_revision_chains_the_parent_and_numbers_the_revision() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("b.bin"),
                "b.bin",
            )
            .await;

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("the second revision must commit");

            assert_ne!(first, second, "each commit must produce its own revision");
            let published = State::deserialize(repository, second)
                .await
                .expect("the second revision must deserialize");
            assert_eq!(
                published.parent_self(),
                first,
                "the second revision must record the first as its parent"
            );
            assert_eq!(
                published.revision_number(),
                2,
                "the revision number must follow the parent's"
            );
        }))
        .await
        .expect("Task failed");
}

/// The handle stays usable: node ids captured before a commit still resolve and
/// the state reports the revision it just published.
#[tokio::test]
async fn commit_in_memory_revision_leaves_the_state_on_the_new_revision() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let node_id = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the revision must commit");

            assert_eq!(
                state.revision(),
                revision,
                "the state must report the revision it published"
            );
            assert!(
                !state.is_dirty(),
                "a published state must not still be dirty"
            );
            let node = state
                .node(repository, node_id)
                .await
                .expect("a node id captured before the commit must still resolve");
            assert_eq!(node.name_hash, hash_string("a.bin"));
        }))
        .await
        .expect("Task failed");
}

/// A failure past the freeze hands back a snapshot of the tree as it was, and the
/// tree it describes is the staged one — still staged, still named, still there.
/// A file with a zero content hash and a non-zero size gets past the validator,
/// which checks no addresses, and is refused by the rehash inside the freeze.
#[tokio::test]
async fn commit_in_memory_revision_hands_back_a_snapshot_when_the_freeze_fails() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let unhashed = Node {
                address: Address::default(),
                ..file("a.bin")
            };
            let node_id = add(&state, repository.clone(), ROOT_NODE, unhashed, "a.bin").await;

            let failure = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect_err("a zero content hash must not reach a revision");

            assert!(
                failure.tree_mutated(),
                "the rehash refuses inside the freeze, got {failure}"
            );
            assert!(
                !failure.restore_from.is_zero(),
                "a mutated tree must carry the snapshot to restore from"
            );

            let restored = State::deserialize(repository.clone(), failure.restore_from)
                .await
                .expect("the snapshot must read back");
            let node = restored
                .node(repository.clone(), node_id)
                .await
                .expect("the staged node must survive in the snapshot");
            assert_eq!(node.name_hash, hash_string("a.bin"));
            assert!(
                node.is_staged(),
                "the snapshot is of the staged tree, so the edit is still staged: 0x{:x}",
                node.flags
            );
            assert_eq!(
                restored.parents()[0],
                Hash::default(),
                "the snapshot predates the commit, so it records no parent yet"
            );
        }))
        .await
        .expect("Task failed");
}

/// The same snapshot, taken on a state that has already published a revision — the
/// case a handle is actually in when a second commit fails. The blocks were
/// serialized once already, so the snapshot has to carry the edits made since.
#[tokio::test]
async fn commit_in_memory_revision_snapshots_a_state_that_already_committed() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let published = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            let unhashed = Node {
                address: Address::default(),
                ..file("b.bin")
            };
            let node_id = add(&state, repository.clone(), ROOT_NODE, unhashed, "b.bin").await;

            let failure = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                published,
                Hash::default(),
                branch,
            )
            .await
            .expect_err("a zero content hash must not reach a revision");
            assert!(failure.tree_mutated(), "got {failure}");

            let restored = State::deserialize(repository.clone(), failure.restore_from)
                .await
                .expect("the snapshot must read back");
            let node = restored
                .node(repository.clone(), node_id)
                .await
                .expect("the edit made since the last commit must be in the snapshot");
            assert_eq!(node.name_hash, hash_string("b.bin"));
            assert!(
                node.is_staged(),
                "the edit must still be staged in the snapshot: 0x{:x}",
                node.flags
            );
            let name = restored
                .node_name_clone(repository, node_id)
                .await
                .expect("the snapshot must carry the node's name");
            assert_eq!(name, "b.bin", "the name table must survive the snapshot");
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn commit_in_memory_revision_stamps_the_timestamp_and_author_when_unset() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the revision must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the revision must deserialize");
            let metadata = Metadata::deserialize(repository, published.metadata_hash())
                .await
                .expect("the revision metadata must deserialize");
            assert!(
                metadata.get_timestamp().unwrap_or_default() > 0,
                "a commit must record when it happened"
            );
            assert_eq!(
                metadata.get_string(CREATED_BY).unwrap_or_default(),
                "test-user",
                "a commit must record who made it"
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn commit_in_memory_revision_keeps_the_timestamp_and_author_the_caller_set() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let mut supplied = metadata_on(branch);
            supplied
                .set_timestamp(1_700_000_000)
                .expect("setting the timestamp must succeed");
            supplied
                .set_string(CREATED_BY, "importer")
                .expect("setting the author must succeed");

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                supplied,
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the revision must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the revision must deserialize");
            let metadata = Metadata::deserialize(repository, published.metadata_hash())
                .await
                .expect("the revision metadata must deserialize");
            assert_eq!(
                metadata.get_timestamp().unwrap_or_default(),
                1_700_000_000,
                "a supplied timestamp must survive"
            );
            assert_eq!(
                metadata.get_string(CREATED_BY).unwrap_or_default(),
                "importer",
                "a supplied author must survive"
            );
        }))
        .await
        .expect("Task failed");
}

/// The stamping rule is to supply what the caller did not, so a value stored
/// under a kind the commit did not expect is still the caller's choice. Reading
/// the key as a string would report it absent and replace it.
#[tokio::test]
async fn commit_in_memory_revision_keeps_an_author_the_caller_stored_as_another_kind() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let mut supplied = metadata_on(branch);
            supplied
                .set_u64(CREATED_BY, 4242)
                .expect("storing the author as a number must succeed");

            let revision = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                supplied,
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the revision must commit");

            let published = State::deserialize(repository.clone(), revision)
                .await
                .expect("the revision must deserialize");
            let metadata = Metadata::deserialize(repository, published.metadata_hash())
                .await
                .expect("the revision metadata must deserialize");
            assert_eq!(
                metadata.get_u64(CREATED_BY).ok(),
                Some(4242),
                "a non-string author must survive as the kind the caller stored"
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn resolve_commit_branch_takes_the_parent_branch_when_the_key_is_unset() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("the first revision must commit");

            assert_eq!(
                resolve_commit_branch(repository, state, &Metadata::new(), first)
                    .await
                    .expect("an unset branch must resolve"),
                branch
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn resolve_commit_branch_rejects_an_initial_revision_with_no_branch() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;

            let error =
                resolve_commit_branch(repository, State::new(), &Metadata::new(), Hash::default())
                    .await
                    .expect_err("an initial revision has no parent to derive a branch from");
            assert!(
                error.is_invalid_arguments(),
                "Expected InvalidArguments, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// A revision written before branch metadata existed, or by something that never
/// recorded it, gives nothing to continue from — and guessing would publish onto
/// a branch the caller never named. A state carrying no metadata reports a zero
/// branch, which is what such a parent looks like to the resolver.
#[tokio::test]
async fn resolve_commit_branch_rejects_a_parent_that_records_no_branch() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;

            let error = resolve_commit_branch(
                repository,
                State::new(),
                &Metadata::new(),
                Hash::from_u64(0x99),
            )
            .await
            .expect_err("a parent with no branch must not be guessed at");
            assert!(
                error.is_invalid_arguments(),
                "Expected InvalidArguments, got {error}"
            );
            assert!(
                error.to_string().contains("records no branch"),
                "the reason must name what is missing, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn resolve_commit_branch_accepts_a_branch_that_branches_from_this_revision() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let parent_branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(parent_branch),
                Hash::default(),
                Hash::default(),
                parent_branch,
            )
            .await
            .expect("the first revision must commit");

            let child_branch = branch_id();
            branch::create(
                repository.clone(),
                &token(),
                child_branch,
                "child",
                branch::default_category(),
                "test-user",
                1,
                vec![BranchPoint {
                    branch: parent_branch,
                    revision: first,
                }],
                false,
                false,
            )
            .await
            .expect("creating the child branch must succeed");

            let mut metadata = Metadata::new();
            metadata
                .set_branch(child_branch)
                .expect("setting the branch must succeed");
            assert_eq!(
                resolve_commit_branch(repository, state, &metadata, first)
                    .await
                    .expect("the first revision on a branch created here must resolve"),
                child_branch
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn resolve_commit_branch_rejects_a_branch_that_does_not_branch_from_this_revision() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let parent_branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state.clone(),
                metadata_on(parent_branch),
                Hash::default(),
                Hash::default(),
                parent_branch,
            )
            .await
            .expect("the first revision must commit");

            let elsewhere = branch_id();
            branch::create(
                repository.clone(),
                &token(),
                elsewhere,
                "elsewhere",
                branch::default_category(),
                "test-user",
                1,
                vec![BranchPoint {
                    branch: parent_branch,
                    revision: Hash::from_u64(0xdead),
                }],
                false,
                false,
            )
            .await
            .expect("creating the other branch must succeed");

            let mut metadata = Metadata::new();
            metadata
                .set_branch(elsewhere)
                .expect("setting the branch must succeed");
            let error = resolve_commit_branch(repository, state, &metadata, first)
                .await
                .expect_err("a branch rooted elsewhere must not accept this revision");
            assert!(
                error.is_invalid_arguments(),
                "Expected InvalidArguments, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// A memory-based handle has no working tree, so a conflict on any kind of node has no file to
/// resolve and no markers to read. The freeze clears the flags of everything it walks, so an
/// unresolved one has to be refused rather than published as settled.
#[tokio::test]
async fn commit_in_memory_revision_rejects_an_unresolved_conflict() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;

            let linked = Node {
                flags: NodeFlags::Link.bits(),
                mode: 0o755,
                name_hash: hash_string("node"),
                child: 7,
                address: Address {
                    hash: Hash::from_u64(0xabcd),
                    context: Context::from(uuid::Uuid::now_v7()),
                },
                ..Default::default()
            };

            for conflicted in [file("node"), directory("node"), linked] {
                let branch = branch_id();
                let state = State::new();
                let node_id = add(&state, repository.clone(), ROOT_NODE, conflicted, "node").await;
                state
                    .node_mark(
                        &repository,
                        node_id,
                        Mark::staged_and_dirty(NodeFlags::StagedMergeConflict, NodeFlags::NoFlags),
                    )
                    .await
                    .expect("marking the conflict must succeed");

                let failure = commit_in_memory_revision(
                    repository.clone(),
                    &token(),
                    state,
                    metadata_on(branch),
                    Hash::default(),
                    Hash::default(),
                    branch,
                )
                .await
                .expect_err("an unresolved conflict must not reach a revision");

                assert!(
                    failure.error.is_conflict(),
                    "Expected Conflict, got {failure}"
                );
                assert!(
                    branch::load_latest(repository.clone(), branch)
                        .await
                        .unwrap_or_default()
                        .is_zero(),
                    "the branch must hold no revision"
                );
            }
        }))
        .await
        .expect("Task failed");
}

/// A node the handle holds moved and marked dirty only, beside a staged add, is committed where
/// the revision the handle loaded holds it: the freeze returns it there, reading that revision
/// rather than the snapshot the commit takes first.
#[tokio::test]
async fn commit_in_memory_revision_returns_a_move_marked_dirty_only() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let a = add(&state, repository.clone(), ROOT_NODE, directory("a"), "a").await;
            let x = add(&state, repository.clone(), a, file("x.bin"), "x.bin").await;
            let b = add(&state, repository.clone(), ROOT_NODE, directory("b"), "b").await;
            add(&state, repository.clone(), b, file("keep.bin"), "keep.bin").await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("committing the first revision must succeed");

            let handle = State::deserialize(repository.clone(), first)
                .await
                .expect("the first revision must deserialize");
            let own = Mark::dirty(NodeFlags::DirtyMove, Ext::Set(NodeExtFlags::NoFlags), true);
            let left = handle
                .node_move(repository.clone(), x, b, NameChange::Keep, own)
                .await
                .expect("moving the node must succeed");
            handle
                .node_mark_destination(&repository, b, own)
                .await
                .expect("marking the destination must succeed");
            handle
                .node_mark_left(
                    &repository,
                    (left, b),
                    Mark::dirty(NodeFlags::Dirty, Ext::Keep, false),
                )
                .await
                .expect("marking the directory left must succeed");
            add(
                &handle,
                repository.clone(),
                ROOT_NODE,
                file("new.bin"),
                "new.bin",
            )
            .await;

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                handle,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("committing the second revision must succeed");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the second revision must deserialize");
            let link = published
                .find_node_link(repository.clone(), "a/x.bin")
                .await
                .expect("the revision must hold the file at its committed path");
            assert_eq!(link.node, x);
            assert!(
                published
                    .find_node_link(repository.clone(), "b/x.bin")
                    .await
                    .is_err_and(|error| error.is_node_not_found()),
                "the revision must not hold the move"
            );
        }))
        .await
        .expect("Task failed");
}

/// A node the handle holds marked dirty as copied only, as `lore dirty copy` marks one, beside
/// a staged add, stays out of the revision, as one marked dirty as added does.
#[tokio::test]
async fn commit_in_memory_revision_leaves_out_a_copy_marked_dirty_only() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let repository = test_repository(mutable).await;
            let branch = branch_id();
            let state = State::new();
            let a = add(&state, repository.clone(), ROOT_NODE, directory("a"), "a").await;
            add(&state, repository.clone(), a, file("x.bin"), "x.bin").await;
            let first = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect("committing the first revision must succeed");

            let handle = State::deserialize(repository.clone(), first)
                .await
                .expect("the first revision must deserialize");
            let copy = Node {
                flags: (NodeFlags::File | NodeFlags::DirtyCopy).bits(),
                ..file("c.bin")
            };
            handle
                .node_add(repository.clone(), a, copy, "c.bin")
                .await
                .expect("adding the copy must succeed");
            handle
                .node_mark(
                    &repository,
                    a,
                    Mark::dirty(NodeFlags::Dirty, Ext::Keep, false),
                )
                .await
                .expect("marking the copy's directory must succeed");
            add(
                &handle,
                repository.clone(),
                ROOT_NODE,
                file("new.bin"),
                "new.bin",
            )
            .await;

            let second = commit_in_memory_revision(
                repository.clone(),
                &token(),
                handle,
                metadata_on(branch),
                first,
                Hash::default(),
                branch,
            )
            .await
            .expect("committing the second revision must succeed");

            let published = State::deserialize(repository.clone(), second)
                .await
                .expect("the second revision must deserialize");
            published
                .find_node_link(repository.clone(), "new.bin")
                .await
                .expect("the revision must hold the staged add");
            assert!(
                published
                    .find_node_link(repository.clone(), "a/c.bin")
                    .await
                    .is_err_and(|error| error.is_node_not_found()),
                "the revision must not hold the copy"
            );
        }))
        .await
        .expect("Task failed");
}

/// A context on fresh stores whose remote holds no branch and stores its fragments on `peer`,
/// uploading what the context writes.
async fn uploading_repository(peer: &Arc<MemoryPeer>) -> Arc<RepositoryContext> {
    let stores = client_stores().await;
    let remote = PagedRemote::new(branch_id(), Hash::default()).refusing(NotFound.into());
    uploading_client_on(&stores, Arc::new(remote), vec![peer.clone()])
}

/// The addresses of the fragments of the State `to` stores that `from` does not, file content
/// left out, which these trees name without storing.
async fn stored_fragments(
    repository: &Arc<RepositoryContext>,
    from: Arc<State>,
    to: Arc<State>,
) -> BTreeSet<Address> {
    collect_fragments(
        repository.clone(),
        from,
        to,
        Collection::All,
        Arc::new(StoreRequestTracker::default()),
    )
    .await
    .expect("the fragments must collect")
    .into_iter()
    .filter(|address| address.context == Context::default())
    .collect()
}

/// Two commits with the upload on leave the remote holding the fragments of their revisions and
/// none of the snapshots of the staged tree each takes before its freeze.
#[tokio::test]
async fn commits_with_the_upload_on_send_the_remote_their_revisions_alone() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let peer = MemoryPeer::new();
            let repository = uploading_repository(&peer).await;
            let branch = branch_id();
            let state = State::new();
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("dir"),
                "dir",
            )
            .await;
            add(&state, repository.clone(), dir, file("a.bin"), "a.bin").await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("b.bin"),
                "b.bin",
            )
            .await;

            let first = commit(&repository, &state, Hash::default(), branch).await;
            let mut expected = stored_fragments(
                &repository,
                State::new(),
                revision_state(&repository, first).await,
            )
            .await;
            let held: BTreeSet<Address> = peer.addresses().into_iter().collect();
            assert_eq!(
                held, expected,
                "the remote must hold the first revision alone"
            );

            add(&state, repository.clone(), dir, file("c.bin"), "c.bin").await;
            let second = commit(&repository, &state, first, branch).await;
            expected.extend(
                stored_fragments(
                    &repository,
                    revision_state(&repository, first).await,
                    revision_state(&repository, second).await,
                )
                .await,
            );
            let held: BTreeSet<Address> = peer.addresses().into_iter().collect();
            assert_eq!(
                held, expected,
                "the remote must hold the two revisions alone"
            );
        })
        .await;
}

/// A freeze failing with the upload on hands back a snapshot that reads back from the local store
/// with the edit staged, and that the remote holds none of.
#[tokio::test]
async fn a_freeze_failing_with_the_upload_on_restores_from_a_snapshot_kept_locally() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let peer = MemoryPeer::new();
            let repository = uploading_repository(&peer).await;
            let branch = branch_id();
            let state = State::new();
            let unhashed = Node {
                address: Address::default(),
                ..file("a.bin")
            };
            let node_id = add(&state, repository.clone(), ROOT_NODE, unhashed, "a.bin").await;

            let failure = commit_in_memory_revision(
                repository.clone(),
                &token(),
                state,
                metadata_on(branch),
                Hash::default(),
                Hash::default(),
                branch,
            )
            .await
            .expect_err("a zero content hash must not reach a revision");
            assert!(failure.tree_mutated(), "got {failure}");

            let restored = State::deserialize(repository.clone(), failure.restore_from)
                .await
                .expect("the snapshot must read back");
            let node = restored
                .node(repository.clone(), node_id)
                .await
                .expect("the staged node must survive in the snapshot");
            assert!(node.is_staged(), "flags 0x{:x}", node.flags);
            let snapshot = stored_fragments(&repository, State::new(), restored).await;
            assert!(
                snapshot.contains(&Address::zero_context_hash(failure.restore_from)),
                "the snapshot's fragments include its state"
            );
            let uploaded: Vec<Address> = peer
                .addresses()
                .into_iter()
                .filter(|address| snapshot.contains(address))
                .collect();
            assert_eq!(
                uploaded,
                Vec::new(),
                "the remote must hold none of the snapshot"
            );
        })
        .await;
}

/// A commit with the upload on that frees an added subtree spanning blocks of its own uploads
/// those blocks with its revision, which names them as its snapshot left them.
#[tokio::test]
async fn a_commit_with_the_upload_on_uploads_the_blocks_its_sweep_freed() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let peer = MemoryPeer::new();
            let repository = uploading_repository(&peer).await;
            let branch = branch_id();
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let first = commit(&repository, &state, Hash::default(), branch).await;

            let gone = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("gone"),
                "gone",
            )
            .await;
            for index in 0..2 * BLOCK_NODE_COUNT {
                let name = format!("{index}.bin");
                add(&state, repository.clone(), gone, file(&name), &name).await;
            }
            state
                .node_discard_pending(
                    repository.clone(),
                    gone,
                    ROOT_NODE,
                    hash_string("gone"),
                    &mut Vec::new(),
                )
                .await
                .expect("the added subtree must detach")
                .expect("the subtree must be where it was added");
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("b.bin"),
                "b.bin",
            )
            .await;

            let second = commit(&repository, &state, first, branch).await;
            let missing: Vec<Address> = stored_fragments(
                &repository,
                State::new(),
                revision_state(&repository, second).await,
            )
            .await
            .into_iter()
            .filter(|address| peer.held(address).is_none())
            .collect();
            assert_eq!(
                missing,
                Vec::new(),
                "the remote must hold the whole revision"
            );
        })
        .await;
}

/// A commit with the upload on uploads the link list it records, which its snapshot wrote first.
#[tokio::test]
async fn a_commit_with_the_upload_on_uploads_its_link_list() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let peer = MemoryPeer::new();
            let repository = uploading_repository(&peer).await;
            let branch = branch_id();
            let linked = RepositoryId::from(uuid::Uuid::now_v7());
            repository.set_disable_upload(true);
            let pin = in_memory::linked_revision(&repository, linked).await;
            repository.set_disable_upload(false);
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            let vendor = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                link_node("vendor", linked, pin),
                "vendor",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    linked,
                    branch,
                    pin,
                    vendor,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("the link must register");

            let revision = commit(&repository, &state, Hash::default(), branch).await;
            let committed = revision_state(&repository, revision).await;
            assert!(
                !committed.link_list_hash().is_zero(),
                "the revision must record a link list"
            );
            let missing: Vec<Address> = stored_fragments(&repository, State::new(), committed)
                .await
                .into_iter()
                .filter(|address| peer.held(address).is_none())
                .collect();
            assert_eq!(
                missing,
                Vec::new(),
                "the remote must hold the whole revision"
            );
        })
        .await;
}
