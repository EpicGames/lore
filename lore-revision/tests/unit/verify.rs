// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

use std::sync::Arc;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
use lore_revision::repository::verify::verify_state_for_commit;
use lore_revision::runtime::Cancellation;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_storage::hash::hash_string;
use lore_storage::local::immutable_store::LocalImmutableStore;

use crate::helper::*;

async fn test_repository(
    path: &std::path::Path,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Arc<RepositoryContext> {
    let immutable_store = LocalImmutableStore::new(
        None,
        lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
    )
    .await
    .expect("Failed to create store");
    let write_token = lore_revision::repository::RepositoryWriteToken::acquire(path).await;
    Arc::new(
        RepositoryContext::new(
            default_repository_creation_args(immutable_store, mutable_store).with_path(path),
        )
        .with_write_token(write_token.share()),
    )
}

fn file(name: &str) -> Node {
    Node {
        flags: NodeFlags::File.bits(),
        mode: 0o644,
        size: 10,
        address: Address {
            hash: Hash::from_u64(1),
            context: Context::from(uuid::Uuid::now_v7()),
        },
        name_hash: hash_string(name),
        ..Default::default()
    }
}

fn directory(name: &str) -> Node {
    Node {
        flags: NodeFlags::NoFlags.bits(),
        mode: 0o755,
        name_hash: hash_string(name),
        ..Default::default()
    }
}

/// Add a node the way a write verb does: `node_add` records nothing on its own,
/// and the validator only walks what carries a staged action.
async fn add(
    state: &State,
    repository: Arc<RepositoryContext>,
    parent: NodeID,
    node: Node,
    name: &str,
) -> NodeID {
    let node_id = state
        .node_add(repository.clone(), parent, node, name)
        .await
        .expect("adding the node must succeed");
    state
        .node_mark(
            &repository,
            node_id,
            Mark::staged_and_dirty(NodeFlags::StagedAdd, NodeFlags::DirtyAdd),
        )
        .await
        .expect("marking the addition must succeed");
    node_id
}

/// Clear a node's change flags, as the commit's freeze does — the node is then
/// indistinguishable from one the loaded revision holds.
async fn settle(state: &State, repository: Arc<RepositoryContext>, node_id: NodeID) {
    let block_index = NodeBlock::index(node_id);
    let block = state
        .block(repository, block_index)
        .await
        .expect("the block must read back");
    {
        let mut writer = block.write_for_tests();
        writer.node(Node::index(node_id)).clear_all_change_flags();
        writer.mark_dirty();
    }
    state.block_modified_for_tests(block, block_index);
}

/// The walk has to accept the ordinary case, or nothing commits.
#[tokio::test]
async fn verify_state_for_commit_accepts_a_tree_with_distinct_names() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("dir"),
                "dir",
            )
            .await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            add(&state, repository.clone(), dir, file("a.bin"), "a.bin").await;
            add(&state, repository.clone(), dir, file("b.bin"), "b.bin").await;

            verify_state_for_commit(repository, state)
                .await
                .expect("a tree with distinct names per directory must verify");
        }))
        .await
        .expect("Task failed");
}

/// Two concurrent calls adding the same name both validate and both apply, which
/// is documented and accepted; this is the net that stops the result being
/// published.
#[tokio::test]
async fn verify_state_for_commit_rejects_two_siblings_with_the_same_name() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("a duplicate child name must not reach a revision");
            assert!(
                error.to_string().contains("shares a name with node"),
                "Expected a duplicate-name rejection, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// The duplicate has to be found wherever it is, not only under the root.
#[tokio::test]
async fn verify_state_for_commit_rejects_a_duplicate_name_inside_a_subdirectory() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("dir"),
                "dir",
            )
            .await;
            let nested = add(
                &state,
                repository.clone(),
                dir,
                directory("nested"),
                "nested",
            )
            .await;
            add(&state, repository.clone(), nested, file("a.bin"), "a.bin").await;
            add(&state, repository.clone(), nested, file("a.bin"), "a.bin").await;

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("a duplicate below the root must not reach a revision");
            assert!(
                error.to_string().contains("shares a name with node"),
                "Expected a duplicate-name rejection, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// Deleting a name and adding it back with a different kind leaves both nodes in
/// the tree until the commit freezes it, so the namesake on its way out must not
/// be read as a collision.
#[tokio::test]
async fn verify_state_for_commit_allows_a_live_namesake_beside_one_staged_for_deletion() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let going = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            state
                .node_delete(repository.clone(), going)
                .await
                .expect("staging the deletion must succeed");
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("a.bin"),
                "a.bin",
            )
            .await;

            verify_state_for_commit(repository, state)
                .await
                .expect("a replacement beside a staged deletion must verify");
        }))
        .await
        .expect("Task failed");
}

/// A stored name that does not hash to the `name_hash` beside it is caught on its
/// own, which the collision check cannot do — that compares hashes to each other
/// and sees nothing wrong with a single node.
#[tokio::test]
async fn verify_state_for_commit_rejects_a_name_hash_that_does_not_match_the_name() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let node_id = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let block_index = NodeBlock::index(node_id);
            let block = state
                .block(repository.clone(), block_index)
                .await
                .expect("the block must read back");
            {
                let mut writer = block.write_for_tests();
                writer.node(Node::index(node_id)).name_hash = hash_string("b.bin");
                writer.mark_dirty();
            }
            state.block_modified_for_tests(block, block_index);

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("a name hash that does not match its name must be rejected");
            assert!(
                error.to_string().contains("invalid name hash"),
                "Expected a name-hash rejection, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// A staged node carrying a name no node may carry is refused, however it got there: the
/// name table it sits in can predate the rule.
#[tokio::test]
async fn verify_state_for_commit_rejects_a_staged_reserved_name() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let node_id = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("xurc"),
                "xurc",
            )
            .await;

            let block_index = NodeBlock::index(node_id);
            let block = state
                .block_with_nametable(repository.clone(), block_index)
                .await
                .expect("the block must read back");
            {
                let mut writer = block.write_for_tests();
                let node = writer.node(Node::index(node_id));
                let (offset, length) = (node.name_offset, node.name_length);
                node.name_hash = hash_string(".urc");
                let (offset, length) = writer
                    .node_name_store_unchecked(b".urc", offset, length)
                    .expect("the unchecked store must accept the name");
                let node = writer.node(Node::index(node_id));
                node.name_offset = offset;
                node.name_length = length;
                writer.mark_dirty();
            }
            state.block_modified_for_tests(block, block_index);

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("a staged node with a reserved name must be rejected");
            assert!(
                error.to_string().contains("reserved node name"),
                "Expected a reserved-name rejection, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// The collision the walk exists to catch: two concurrent calls raced one name,
/// the loser's node is already in the loaded revision, and the winner's is staged
/// beside it. Only one of the pair is staged, so comparing staged names to each
/// other would miss it.
#[tokio::test]
async fn verify_state_for_commit_rejects_a_staged_name_a_settled_sibling_holds() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let settled = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;
            settle(&state, repository.clone(), settled).await;
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("a.bin"),
                "a.bin",
            )
            .await;

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("a staged name a sibling already holds must not be published");
            assert!(
                error.to_string().contains("shares a name with node"),
                "Expected a duplicate-name rejection, got {error}"
            );
        }))
        .await
        .expect("Task failed");
}

/// A settled pair of namesakes is left alone even where the walk does read it:
/// this directory is staged and holds a staged file, so both namesakes are
/// compared, and only the rule that one side of a pair must be staged keeps
/// them from being reported.
#[tokio::test]
async fn verify_state_for_commit_allows_two_settled_namesakes_in_a_staged_directory() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("dir"),
                "dir",
            )
            .await;
            let first = add(&state, repository.clone(), dir, file("dup"), "dup").await;
            let second = add(&state, repository.clone(), dir, file("dup"), "dup").await;
            for node_id in [first, second] {
                settle(&state, repository.clone(), node_id).await;
            }

            add(&state, repository.clone(), dir, file("new.bin"), "new.bin").await;

            verify_state_for_commit(repository, state)
                .await
                .expect("a settled pair of namesakes must not be reported");
        }))
        .await
        .expect("Task failed");
}

/// The walk descends only into staged directories, so a settled subtree costs
/// nothing to commit past — and a duplicate inside one is not reported, because
/// it came from a revision that was validated when it was published. Something
/// outside the subtree is staged, or the walk would have no work and the test
/// would pass without exercising the descent rule at all.
#[tokio::test]
async fn verify_state_for_commit_does_not_read_a_settled_subtree() {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let settled_dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("settled"),
                "settled",
            )
            .await;
            let first = add(&state, repository.clone(), settled_dir, file("dup"), "dup").await;
            let second = add(&state, repository.clone(), settled_dir, file("dup"), "dup").await;
            for node_id in [settled_dir, first, second] {
                settle(&state, repository.clone(), node_id).await;
            }

            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("staged.bin"),
                "staged.bin",
            )
            .await;

            verify_state_for_commit(repository, state)
                .await
                .expect("a settled subtree must not be walked, duplicate or not");
        }))
        .await
        .expect("Task failed");
}

/// Point a node's parent link at `parent`, which is not the directory whose chain holds it, so
/// a walk of that chain fails with `InvalidNodeHierarchy`.
async fn misparent(
    state: &State,
    repository: Arc<RepositoryContext>,
    node_id: NodeID,
    parent: NodeID,
) {
    let block_index = NodeBlock::index(node_id);
    let block = state
        .block(repository, block_index)
        .await
        .expect("the block must read back");
    {
        let mut writer = block.write_for_tests();
        writer.node(Node::index(node_id)).parent = parent;
        writer.mark_dirty();
    }
    state.block_modified_for_tests(block, block_index);
}

/// The walk visits the staged directories depth first, each before the directories below it and
/// siblings in name-hash order, and reports the first invalid one in that order. Of three sibling
/// directories, added in an order that is neither their name-hash order nor its reverse, the
/// first in name-hash order holds a broken parent link two levels down, and the other two each
/// hold a duplicate name one level down, so a walk breadth first, in reverse name-hash order or in
/// the order of the directory's chain reports a duplicate, a different variant. A staged file and a
/// settled directory before the three in name-hash order are left out of the walk, which still
/// reaches the first.
#[tokio::test]
async fn verify_state_for_commit_reports_the_first_invalid_directory_depth_first_in_name_hash_order()
 {
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let mut siblings = ["alpha", "beta", "gamma", "delta", "epsilon"];
            siblings.sort_unstable_by_key(|name| hash_string(name));
            let [staged_file, settled, first, middle, last] = siblings;

            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file(staged_file),
                staged_file,
            )
            .await;
            let settled_dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(settled),
                settled,
            )
            .await;
            settle(&state, repository.clone(), settled_dir).await;
            let middle_dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(middle),
                middle,
            )
            .await;
            let first_dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(first),
                first,
            )
            .await;
            let last_dir = add(&state, repository.clone(), ROOT_NODE, directory(last), last).await;
            for dir in [middle_dir, last_dir] {
                add(&state, repository.clone(), dir, file("dup"), "dup").await;
                add(&state, repository.clone(), dir, file("dup"), "dup").await;
            }
            let nested = add(
                &state,
                repository.clone(),
                first_dir,
                directory("nested"),
                "nested",
            )
            .await;
            let misparented = add(&state, repository.clone(), nested, file("a.bin"), "a.bin").await;
            misparent(&state, repository.clone(), misparented, first_dir).await;

            let error = verify_state_for_commit(repository, state)
                .await
                .expect_err("an invalid directory must not reach a revision");
            assert!(
                matches!(error, RepositoryError::InvalidNodeHierarchy(_)),
                "Expected the broken parent link below {first} first, got {error:?}"
            );
        }))
        .await
        .expect("Task failed");
}

/// The walk checks for a cancel once before it reads each directory it visits, at any depth, and
/// a cancel at the check of the deepest one stops it with `Cancelled`.
#[tokio::test]
async fn verify_state_for_commit_checks_for_a_cancel_before_each_directory() {
    const DEPTH: usize = 200;
    let (_immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let tempdir = generate_tempdir();
            let repository = test_repository(tempdir.path(), mutable).await;
            let state = State::new();

            let mut parent = ROOT_NODE;
            for _ in 0..DEPTH {
                parent = add(&state, repository.clone(), parent, directory("dir"), "dir").await;
            }
            add(&state, repository.clone(), parent, file("a.bin"), "a.bin").await;

            let in_the_walk = |site: &&'static std::panic::Location<'static>| {
                std::path::Path::new(site.file())
                    .ends_with(std::path::Path::new("repository").join("verify.rs"))
            };

            let call = Cancellation::new();
            let counting = test_util::start_sweep(&call, 0);
            let verified = LORE_CONTEXT
                .scope(
                    cancellable_test_execution(call.clone()),
                    verify_state_for_commit(repository.clone(), state.clone()),
                )
                .await;
            test_util::end_sweep(&counting);
            assert!(verified.is_ok(), "{verified:?}");
            let sites = counting.sites();
            assert_eq!(
                sites.iter().filter(|site| in_the_walk(site)).count(),
                DEPTH + 1,
                "{sites:?}"
            );
            let deepest = sites
                .iter()
                .rposition(in_the_walk)
                .expect("the walk checks");

            let call = Cancellation::new();
            let stopping = test_util::start_sweep(&call, deepest + 1);
            let verified = LORE_CONTEXT
                .scope(
                    cancellable_test_execution(call.clone()),
                    verify_state_for_commit(repository, state),
                )
                .await;
            test_util::end_sweep(&stopping);
            assert!(
                matches!(verified, Err(RepositoryError::Cancelled(_))),
                "{verified:?}"
            );
        }))
        .await
        .expect("Task failed");
}
