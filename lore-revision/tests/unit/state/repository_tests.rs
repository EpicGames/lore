// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use bytes::Bytes;
use futures::FutureExt;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_base::types::Address;
use lore_base::types::CloneHeapAlloc;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::ZeroHeapAlloc;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Collection;
use lore_revision::state::Content;
use lore_revision::state::Rewrite;
use lore_revision::state::State;
use lore_revision::state::StateData;
use lore_revision::state::StateError;
use lore_revision::state::collect_fragments;
use lore_revision::state::collect_new_fragments;
use lore_revision::util::request_tracker::CollectStep;
use lore_revision::util::request_tracker::StoreRequestTracker;
use lore_storage::hash::hash_string;
use lore_storage::local::immutable_store::LocalImmutableStore;
use zerocopy::IntoBytes;

use crate::helper::*;

#[test]
fn size() {
    assert_eq!(
        std::mem::size_of::<StateData>(),
        320,
        "State data size is invalid"
    );
}

#[test]
fn clone_block_data() {
    // Create a node block data with some random data
    let mut block = NodeBlockData::new_from_heap_zeroed();
    block.flags = NodeBlockFlags::Dirty.as_u32();
    block.node[100].flags = NodeFlags::Discarded.as_u32() as u16;
    block.node_count = 150;

    // Clone it
    let cloned = block.clone_on_heap();
    assert_ne!(cloned.as_bytes().as_ptr(), block.as_bytes().as_ptr());
    assert_eq!(cloned.as_bytes(), block.as_bytes());
}

/// A state can be serialized more than once, and the second write carries the edits
/// made between the two.
///
/// Every link in that chain is asserted: `serialize` releases the blocks it wrote, so
/// an edit after it finds them clean, registers itself and marks the state dirty
/// again; the second `serialize` then has something to write and returns a signature
/// of its own; and the edit is read back out of that signature, because a serialize
/// that wrote nothing returns the first signature and is otherwise indistinguishable
/// from one that worked.
#[tokio::test]
async fn serialize_twice_writes_the_edits_made_between() {
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");
            let write_token =
                lore_revision::repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(&path),
                )
                .with_write_token(write_token.share()),
            );

            let state = State::new();
            state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        name_hash: hash_string("first"),
                        ..Default::default()
                    },
                    "first",
                )
                .await
                .expect("Failed to add the first node");
            let first = state
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize");

            let second_node = state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        name_hash: hash_string("second"),
                        ..Default::default()
                    },
                    "second",
                )
                .await
                .expect("Failed to add the second node");
            assert!(
                state.is_dirty(),
                "an edit after a serialize must mark the state dirty again"
            );

            let second = state
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize again");
            assert_ne!(
                first, second,
                "a state with a new edit must serialize to a new signature"
            );

            let restored = State::deserialize(repository.clone(), second)
                .await
                .expect("Failed to deserialize");
            let node = restored
                .node(repository, second_node)
                .await
                .expect("Failed to read the node back");
            assert_eq!(
                node.name_hash,
                hash_string("second"),
                "the second serialize must carry the edit made after the first"
            );
        }))
        .await
        .expect("Task failed");
}

/// The block that goes into the store has to be the block that is in
/// memory, byte for byte: `State::serialize` writes it straight from its
/// lock, so anything the runtime keeps in the block - the dirty flag above
/// all - would otherwise be written out with it.
#[tokio::test]
async fn a_serialized_block_is_the_block_in_memory() {
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");
            let write_token =
                lore_revision::repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(&path),
                )
                .with_write_token(write_token.share()),
            );

            let state = State::new();
            state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        name_hash: hash_string("only"),
                        ..Default::default()
                    },
                    "only",
                )
                .await
                .expect("Failed to add the node");
            let signature = state
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize");

            let live = state
                .block(repository.clone(), 0)
                .await
                .expect("Failed to read the block back in memory");
            assert!(
                !live.read().is_dirty(),
                "serialize must release the blocks it wrote"
            );
            assert_eq!(
                live.read().node_block().flags & NODE_BLOCK_RUNTIME_FLAGS,
                0,
                "the runtime flags must be held outside the block data"
            );

            let restored = State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize");
            let stored = restored
                .block(repository.clone(), 0)
                .await
                .expect("Failed to read the block back from the store");

            assert_eq!(
                stored.read().node_block().flags & NODE_BLOCK_RUNTIME_FLAGS,
                0,
                "the runtime flags must not reach the store"
            );
            assert_eq!(
                live.read().node_block().as_bytes(),
                stored.read().node_block().as_bytes(),
                "the stored block must be the in-memory block byte for byte"
            );
        }))
        .await
        .expect("Task failed");
}

/// A state that rehashes its node names rewrites its blocks unchanged. `force_rehash_names`
/// takes the path of a state read in a format before `LowerCaseHash`.
#[tokio::test]
async fn a_state_rehashing_its_node_names_rewrites_its_blocks_unchanged() {
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");
            let write_token =
                lore_revision::repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(&path),
                )
                .with_write_token(write_token.share()),
            );

            let state = State::new();
            state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        name_hash: hash_string("only"),
                        ..Default::default()
                    },
                    "only",
                )
                .await
                .expect("Failed to add the node");
            let signature = state
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize");

            let rehashing = State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize");
            rehashing.force_rehash_names();
            rehashing.mark_dirty();
            let rehashed = rehashing
                .serialize(repository, &write_token)
                .await
                .expect("Failed to serialize while rehashing");

            assert_eq!(
                rehashed, signature,
                "rewriting the blocks unchanged must give the same signature"
            );
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn a_cancelled_tree_walk_returns_no_tree() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                rand::random::<RepositoryId>(),
                lore_revision::state::allow_all_repositories(),
            ));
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

            let cancellation = lore_revision::runtime::Cancellation::new();
            cancellation.cancel();
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation),
            );
            for path in ["", "missing"] {
                let Err(err) = LORE_CONTEXT
                    .scope(
                        cancelled.clone(),
                        lore_revision::state::gather_tree_paths(
                            state.clone(),
                            repository.clone(),
                            lore_revision::util::path::RelativePath::new_from_initial_path(path)
                                .expect("a valid path"),
                            0,
                            false,
                        ),
                    )
                    .await
                else {
                    panic!("a cancelled walk of {path:?} returns no tree");
                };
                assert!(err.is_cancelled(), "{path:?}: {err:?}");
            }
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn a_cancelled_fragment_collection_returns_no_list() {
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");
            let write_token =
                lore_revision::repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(immutable_store.clone(), mutable_store)
                        .with_path(&path),
                )
                .with_write_token(write_token.share()),
            );

            let state_from = State::new();
            let state_to = State::new();
            let name = "test-node";
            let node = Node {
                name_hash: hash_string(name),
                ..Default::default()
            };
            state_to
                .node_add(repository.clone(), ROOT_NODE, node, name)
                .await
                .expect("Failed to add node");
            state_from
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize from state");
            let signature_to = state_to
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize to state");
            let state_to = State::deserialize(repository.clone(), signature_to)
                .await
                .expect("Failed to deserialize state");

            let cancellation = lore_revision::runtime::Cancellation::new();
            cancellation.cancel();
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation),
            );
            let err = LORE_CONTEXT
                .scope(
                    cancelled,
                    collect_new_fragments(
                        repository.clone(),
                        state_from,
                        state_to,
                        true,
                        Arc::new(StoreRequestTracker::with_lookup_limit(
                            std::num::NonZeroUsize::new(2).unwrap(),
                        )),
                    ),
                )
                .await
                .expect_err("a cancelled collection returns no list");
            assert!(err.is_cancelled(), "{err:?}");
        }))
        .await
        .expect("Task failed");
}

#[tokio::test]
async fn collect_new_name_fragments() {
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();

            // Create an explicit immutable store to access some test functions
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");

            let write_token =
                lore_revision::repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(&path),
                )
                .with_write_token(write_token.share()),
            );

            let state_from = State::new();

            let name = "test-node";
            let node = Node {
                name_hash: hash_string(name),
                ..Default::default()
            };
            state_from
                .node_add(repository.clone(), ROOT_NODE, node, "test-node")
                .await
                .expect("Failed to add node");
            let signature_from = state_from
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize from state");

            let state_to = State::deserialize(repository.clone(), signature_from)
                .await
                .expect("Failed to deserialize state");

            let _signature_to = state_to
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize to state");

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                fragments.is_empty(),
                "Unmodified state does not yield empty collection of new fragments"
            );

            let other_name = "other-test-node";
            let other_node = Node {
                name_hash: hash_string(other_name),
                ..Default::default()
            };
            state_to
                .node_add(repository.clone(), ROOT_NODE, other_node, other_name)
                .await
                .expect("Failed to add node");

            let signature_to = state_to
                .serialize(repository.clone(), &write_token)
                .await
                .expect("Failed to serialize to state");

            let state_to = State::deserialize(repository.clone(), signature_to)
                .await
                .expect("Failed to deserialize state");

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                !fragments.is_empty(),
                "Modified state yielded empty collection of new fragments"
            );

            let name_fragment = state_to
                .block(repository.clone(), 0)
                .await
                .expect("Failed to access node block")
                .read()
                .raw()
                .name_table;

            // Hack to mark all data as durably stored
            immutable_store.mark_all_as_durably_stored().await;

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                fragments.is_empty(),
                "New fragments not empty after all data marked as durably stored"
            );

            // Hack to mark all data as durably stored
            let name_address = Address::zero_context_hash(name_fragment);
            immutable_store
                .mark_as_not_durably_stored(repository.id, name_address)
                .await;

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                fragments.contains(&name_address),
                "Name table not collected as new fragment after marked as not durably stored"
            );
        }))
        .await
        .expect("Test task failed");
}

/// A revision metadata value of type Address names a payload held in a
/// fragment of its own, which the walk collects so the payload reaches the
/// peer with the revision it belongs to.
///
/// The payload is written before the value names it, so the first collection
/// pins that a blob the metadata does not name stays out: without it the
/// assertion that follows would hold for a walk that collected everything in
/// the store.
#[tokio::test]
async fn collect_new_revision_metadata_fragments() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture =
                test_repository_create(immutable_store, mutable_store, repository_id).await;
            let repository = fixture.repository.clone();
            let write_token = &fixture.write_token;

            let payload = lore_revision::immutable::write(
                repository.clone(),
                Context::default(),
                Bytes::from_static(b"revision metadata payload"),
                lore_revision::immutable::write_options_from_repository(repository.clone()),
            )
            .await
            .expect("Failed to write the metadata payload");

            let state_from = State::new();
            state_from
                .serialize(repository.clone(), write_token)
                .await
                .expect("Failed to serialize from state");

            let state_to = State::new();
            state_to
                .serialize(repository.clone(), write_token)
                .await
                .expect("Failed to serialize to state");

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                !fragments.contains(&payload),
                "A payload no metadata names was collected"
            );

            let mut metadata = Metadata::new();
            metadata
                .set_address("build-artifact", payload)
                .expect("Failed to set the metadata address");
            let metadata_hash = metadata
                .serialize(repository.clone())
                .await
                .expect("Failed to serialize the metadata");

            state_to.set_metadata_hash(metadata_hash);
            state_to
                .serialize(repository.clone(), write_token)
                .await
                .expect("Failed to serialize to state");

            let fragments = collect_new_fragments(
                repository.clone(),
                state_from.clone(),
                state_to.clone(),
                true,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                )),
            )
            .await
            .expect("Failed to collect fragments");

            assert!(
                fragments.contains(&Address::zero_context_hash(metadata_hash)),
                "The blob holding the revision metadata was not collected"
            );
            assert!(
                fragments.contains(&payload),
                "The payload the revision metadata names was not collected"
            );
        }))
        .await
        .expect("Test task failed");
}

fn file_content(hash: u64) -> Address {
    Address {
        hash: Hash::from_u64(hash),
        context: Context::default(),
    }
}

fn file_node(name: &str, content: Address) -> Node {
    Node {
        flags: NodeFlags::File.bits(),
        mode: 0o644,
        size: 10,
        address: content,
        name_hash: hash_string(name),
        ..Default::default()
    }
}

mod collect_new_fragments {
    use super::*;

    /// Each file in the new revision is paired with the file of the same name in the old
    /// revision, regardless of their order in the two sibling chains. Only content that the old
    /// revision doesn't name at that path is collected.
    ///
    /// No content is in the store, so an unpaired file would be collected. That is what makes
    /// the absence of every unchanged file's content a check of the pairing.
    #[tokio::test]
    async fn pairs_files_by_name() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
            runtime()
                .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                    let fixture =
                        test_repository_create(immutable_store, mutable_store, repository_id).await;
                    let repository = fixture.repository.clone();
                    let write_token = &fixture.write_token;

                    const FILE_COUNT: u64 = 64;
                    let state_from = State::new();
                    let mut file_ids = vec![];
                    for index in 0..FILE_COUNT {
                        let name = format!("file-{index:03}");
                        let file_id = state_from
                            .node_add(
                                repository.clone(),
                                ROOT_NODE,
                                file_node(&name, file_content(1000 + index)),
                                &name,
                            )
                            .await
                            .expect("Failed to add a file");
                        file_ids.push(file_id);
                    }
                    let signature_from = state_from
                        .serialize(repository.clone(), write_token)
                        .await
                        .expect("Failed to serialize from state");

                    let state_to = State::deserialize(repository.clone(), signature_from)
                        .await
                        .expect("Failed to deserialize state");
                    state_to
                        .node_rewrite(
                            &repository,
                            file_ids[10],
                            &Content {
                                mode: 0o644,
                                size: 10,
                                address: file_content(2000),
                            },
                            Rewrite::Plain,
                        )
                        .await
                        .expect("Failed to modify a file");
                    state_to
                        .node_delete(repository.clone(), file_ids[20])
                        .await
                        .expect("Failed to delete a file");
                    for (name, content) in [("added-a", 3000), ("added-b", 3001)] {
                        state_to
                            .node_add(
                                repository.clone(),
                                ROOT_NODE,
                                file_node(name, file_content(content)),
                                name,
                            )
                            .await
                            .expect("Failed to add a file");
                    }
                    let signature_to = state_to
                        .serialize(repository.clone(), write_token)
                        .await
                        .expect("Failed to serialize to state");
                    let state_to = State::deserialize(repository.clone(), signature_to)
                        .await
                        .expect("Failed to deserialize state");

                    let fragments = collect_new_fragments(
                        repository.clone(),
                        state_from.clone(),
                        state_to.clone(),
                        true,
                        Arc::new(StoreRequestTracker::with_lookup_limit(std::num::NonZeroUsize::new(2).unwrap())),
                    )
                    .await
                    .expect("Failed to collect fragments");

                    for content in [2000, 3000, 3001] {
                        assert!(
                            fragments.contains(&file_content(content)),
                            "Content {content} of a modified or added file was not collected"
                        );
                    }
                    for index in 0..FILE_COUNT {
                        assert!(
                            !fragments.contains(&file_content(1000 + index)),
                            "Content of file-{index:03} was collected, which the old revision already names"
                        );
                    }
                }))
                .await
                .expect("Test task failed");
    }

    /// The collection a push makes of a revision against its parent, of [`Collection::New`],
    /// fails as invalid arguments where the revision holds two nodes of one folded name in a
    /// directory it adds or changes, at the root or below it, the directory taking a new address as
    /// a commit gives it, and collects where it leaves a directory holding such a pair as the
    /// parent holds it.
    #[tokio::test]
    async fn fails_for_a_pair_of_names_differing_only_in_case_in_a_changed_directory() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                let repository = fixture.repository.clone();
                let write_token = &fixture.write_token;
                let stored = async |state: Arc<State>| {
                    let signature = state
                        .serialize(repository.clone(), write_token)
                        .await
                        .expect("Failed to serialize a state");
                    State::deserialize(repository.clone(), signature)
                        .await
                        .expect("Failed to deserialize a state")
                };
                let adding = async |parent: &Arc<State>, directory: &str, name: &str| {
                    let state = stored(parent.clone()).await;
                    let directory = if directory.is_empty() {
                        ROOT_NODE
                    } else {
                        let node = state
                            .find_node_link(repository.clone(), directory)
                            .await
                            .expect("Failed to find the directory")
                            .node;
                        let block = state
                            .block(repository.clone(), NodeBlock::index(node))
                            .await
                            .expect("Failed to read the directory's block");
                        state.node_edit_for_tests(&block, node, |held| {
                            held.address.hash = Hash::from_u64(hash_string(name));
                        });
                        node
                    };
                    state
                        .node_add(
                            repository.clone(),
                            directory,
                            file_node(name, file_content(hash_string(name))),
                            name,
                        )
                        .await
                        .expect("Failed to add a file");
                    stored(state).await
                };
                let collected = async |from: &Arc<State>, to: &Arc<State>| {
                    collect_fragments(
                        repository.clone(),
                        from.clone(),
                        to.clone(),
                        Collection::New,
                        Arc::new(StoreRequestTracker::default()),
                    )
                    .await
                };

                let parent = State::new();
                let directory = parent
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        Node {
                            name_hash: hash_string("d"),
                            ..Default::default()
                        },
                        "d",
                    )
                    .await
                    .expect("Failed to add a directory");
                parent
                    .node_add(
                        repository.clone(),
                        directory,
                        file_node("a.txt", file_content(1)),
                        "a.txt",
                    )
                    .await
                    .expect("Failed to add a file");
                let parent = stored(parent).await;

                for (directory, name) in [("", "D"), ("d", "A.TXT")] {
                    let pair = adding(&parent, directory, name).await;
                    match collected(&parent, &pair).await {
                        Err(error) => assert!(error.is_invalid_arguments(), "{name}: {error}"),
                        Ok(_) => panic!("{name}: the collection succeeded"),
                    }
                }

                let pair = adding(&parent, "d", "A.TXT").await;
                let beside = adding(&pair, "", "e.txt").await;
                let fragments = collected(&pair, &beside)
                    .await
                    .expect("Failed to collect beside the pair");
                assert!(fragments.contains(&file_content(hash_string("e.txt"))));
            }))
            .await
            .expect("Test task failed");
    }

    /// Every content fragment a collection looks up in the store is counted as a lookup by the
    /// tracker it is given, so each added file adds at least one lookup.
    #[tokio::test]
    async fn counts_its_fragment_lookups() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                let repository = fixture.repository.clone();
                let write_token = &fixture.write_token;

                let state_from = State::new();
                let signature_from = state_from
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize from state");

                let state_to = State::deserialize(repository.clone(), signature_from)
                    .await
                    .expect("Failed to deserialize state");
                const ADDED: u64 = 8;
                for index in 0..ADDED {
                    let name = format!("added-{index}");
                    state_to
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            file_node(&name, file_content(4000 + index)),
                            &name,
                        )
                        .await
                        .expect("Failed to add a file");
                }
                let signature_to = state_to
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize to state");
                let state_to = State::deserialize(repository.clone(), signature_to)
                    .await
                    .expect("Failed to deserialize state");

                let tracker = Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                ));
                let collected = std::time::Instant::now();
                collect_new_fragments(
                    repository.clone(),
                    state_from.clone(),
                    state_to.clone(),
                    true,
                    tracker.clone(),
                )
                .await
                .expect("Failed to collect fragments");

                assert!(
                    tracker.lookups() >= ADDED,
                    "{} lookups counted for {ADDED} added files",
                    tracker.lookups()
                );
                assert!(tracker.peak_lookups_in_flight() >= 1);
                let elapsed = collected.elapsed();
                let steps = tracker.collect_steps().expect("the collection is timed");
                for step in CollectStep::ALL {
                    let finished = steps
                        .finished(step)
                        .unwrap_or_else(|| panic!("{} finished in {steps}", step.label()));
                    assert!(
                        finished <= elapsed,
                        "{} finished within the collection in {steps}",
                        step.label()
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// The tracker passed to the collection counts each metadata blob referenced by a changed
    /// file metadata block as one metadata read, and records the peak of those reads in flight.
    /// One block reads its blobs one at a time.
    #[tokio::test]
    async fn counts_its_metadata_reads() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                let repository = fixture.repository.clone();
                let write_token = &fixture.write_token;

                const CHANGED: u64 = 6;
                let state_from = State::new();
                let mut nodes = vec![];
                for index in 0..CHANGED {
                    let name = format!("dir-{index}");
                    let node = state_from
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&name),
                                ..Default::default()
                            },
                            &name,
                        )
                        .await
                        .expect("Failed to add a node");
                    nodes.push(node);
                }
                let signature_from = state_from
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize from state");

                let state_to = State::deserialize(repository.clone(), signature_from)
                    .await
                    .expect("Failed to deserialize state");
                let block_index = NodeFileMetadataBlock::index(node_to_file_metadata(nodes[0]));
                let metadata_block = state_to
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
                    let mut metadata = Metadata::new();
                    metadata
                        .set_address("payload", file_content(5000 + index as u64))
                        .expect("Failed to set the metadata address");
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
                state_to.block_file_metadata_modified(metadata_block, block_index);
                state_to.mark_dirty();
                let signature_to = state_to
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize to state");
                let state_to = State::deserialize(repository.clone(), signature_to)
                    .await
                    .expect("Failed to deserialize state");

                let tracker = Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(2).unwrap(),
                ));
                collect_new_fragments(
                    repository.clone(),
                    state_from.clone(),
                    state_to.clone(),
                    true,
                    tracker.clone(),
                )
                .await
                .expect("Failed to collect fragments");

                assert_eq!(tracker.metadata_reads(), CHANGED);
                assert_eq!(tracker.peak_metadata_reads_in_flight(), 1);
            }))
            .await
            .expect("Test task failed");
    }

    mod missing_block_list {
        use lore_base::error::AddressNotFound;
        use lore_revision::util::request_tracker::CollectSteps;
        use lore_revision::util::request_tracker::StepState;
        use lore_storage::ImmutableStore;

        use super::*;
        use crate::state::repository_tests::block_single_flight::Seed;
        use crate::state::repository_tests::block_single_flight::seeded_repository;

        /// Collects the seeded state against an empty one after obliterating `list`, which fails
        /// the collection. Asserts the failure names `list`, and answers where each step stood.
        async fn steps_after_losing(list: fn(&Seed) -> Address) -> CollectSteps {
            let (_, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            #[allow(clippy::disallowed_methods)]
            runtime()
                .spawn(LORE_CONTEXT.scope(execution, async move {
                    let seed = Box::pin(seeded_repository(mutable_store)).await;
                    let state_to = State::deserialize(seed.repository.clone(), seed.signature)
                        .await
                        .expect("Failed to deserialize state");
                    seed.store
                        .clone()
                        .obliterate(seed.repository.id, list(&seed), Arc::default())
                        .await
                        .expect("Failed to obliterate the block list");

                    let tracker = Arc::new(StoreRequestTracker::with_lookup_limit(
                        std::num::NonZeroUsize::new(2).unwrap(),
                    ));
                    let err = collect_new_fragments(
                        seed.repository.clone(),
                        State::new(),
                        state_to,
                        true,
                        tracker.clone(),
                    )
                    .await
                    .expect_err("a collection missing a block list fails");
                    let missing = err
                        .as_address_not_found()
                        .unwrap_or_else(|| panic!("the failure names a missing address: {err}"));
                    assert_eq!(
                        missing.address,
                        AddressNotFound::from(list(&seed)).address,
                        "the failure names the obliterated list"
                    );
                    tracker.collect_steps().expect("the collection is timed")
                }))
                .await
                .expect("Test task failed")
        }

        /// A collection that cannot read the file metadata block list never reaches the metadata
        /// blobs, which stay waiting, while the list's own step finishes.
        #[tokio::test]
        async fn a_lost_file_metadata_block_list_leaves_the_blobs_waiting() {
            let steps = steps_after_losing(|seed| seed.metadata_list).await;

            assert_eq!(
                steps.state(CollectStep::FileMetadataBlobs),
                StepState::Waiting,
                "{steps}"
            );
            steps
                .finished(CollectStep::ToFileMetadataBlocks)
                .unwrap_or_else(|| panic!("the failed list read finished in {steps}"));
        }

        /// A collection that cannot read the node block list has no blocks to diff, so the name
        /// tables and the changed node blocks stay waiting.
        #[tokio::test]
        async fn a_lost_node_block_list_leaves_the_diff_steps_waiting() {
            let steps = steps_after_losing(|seed| seed.node_list).await;

            for step in [CollectStep::NewNames, CollectStep::NewNodeBlocks] {
                assert_eq!(steps.state(step), StepState::Waiting, "{steps}");
            }
            steps
                .finished(CollectStep::ToNodeBlocks)
                .unwrap_or_else(|| panic!("the failed list read finished in {steps}"));
        }
    }

    mod oversized_block_list {
        use super::*;
        use crate::state::repository_tests::block_single_flight::Seed;
        use crate::state::repository_tests::block_single_flight::seeded_repository;

        /// Replaces the content at `list` with a list of one hole, larger than a tree's block
        /// address list can be and small enough to allocate.
        async fn declare_oversized(seed: &Seed, list: Address) {
            store_list_of_one_hole(
                &seed.repository.immutable_store(),
                seed.repository.id,
                list,
                64 * 1024 * 1024,
            )
            .await;
        }

        /// A collection, and a block lookup, refuse a block address list larger than a tree's.
        #[tokio::test]
        async fn a_block_list_over_the_tree_limit_is_oversized() {
            for list in [
                |seed: &Seed| seed.node_list,
                |seed: &Seed| seed.metadata_list,
            ] {
                let (_, mutable_store, execution) =
                    test_store_create().await.expect("Failed to create stores");

                #[allow(clippy::disallowed_methods)]
                runtime()
                    .spawn(LORE_CONTEXT.scope(execution, async move {
                        let seed = Box::pin(seeded_repository(mutable_store)).await;
                        declare_oversized(&seed, list(&seed)).await;

                        let state_to = State::deserialize(seed.repository.clone(), seed.signature)
                            .await
                            .expect("Failed to deserialize state");
                        let err = collect_new_fragments(
                            seed.repository.clone(),
                            State::new(),
                            state_to,
                            true,
                            Arc::new(StoreRequestTracker::default()),
                        )
                        .await
                        .expect_err("a collection over an oversized list fails");
                        assert!(err.is_oversized(), "{err}");

                        let state = State::deserialize(seed.repository.clone(), seed.signature)
                            .await
                            .expect("Failed to deserialize state");
                        let looked_up = if list(&seed) == seed.node_list {
                            state.block(seed.repository.clone(), 0).await.map(drop)
                        } else {
                            state
                                .block_file_metadata(seed.repository.clone(), 0)
                                .await
                                .map(drop)
                        };
                        let err = looked_up.expect_err("a lookup over an oversized list fails");
                        assert!(err.is_oversized(), "{err}");
                    }))
                    .await
                    .expect("Test task failed");
            }
        }
    }
}

/// A delta is read up to the entries the tree counts for it, and one holding more is `Oversized`,
/// as is any delta where the tree counts none.
#[tokio::test]
async fn a_delta_holding_more_entries_than_its_count_is_oversized() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                lore_revision::state::allow_all_repositories(),
            ));
            let entries = [
                NodeDelta::from_node_and_flags(1, 0),
                NodeDelta::from_node_and_flags(2, 0),
            ];
            let delta = lore_revision::immutable::write(
                repository.clone(),
                Context::default(),
                Bytes::copy_from_slice(entries.as_bytes()),
                lore_revision::immutable::write_options_from_repository(repository.clone()),
            )
            .await
            .expect("Failed to store the delta");
            let state = State::new();
            state
                .tree(repository.clone())
                .await
                .expect("Failed to load the tree");

            state
                .set_delta_block(delta.hash, entries.len())
                .expect("Failed to set the delta");
            let read = state
                .delta_block(repository.clone())
                .await
                .expect("a delta within its count reads");
            assert_eq!(read.len(), entries.as_bytes().len());

            state
                .set_delta_block(Hash::default(), 0)
                .expect("Failed to clear the delta");
            state
                .set_delta_block(delta.hash, entries.len() - 1)
                .expect("Failed to set the delta");
            let err = state
                .delta_block(repository.clone())
                .await
                .expect_err("a delta over its count fails");
            assert!(err.is_oversized(), "{err}");

            state
                .set_delta_block(Hash::default(), 0)
                .expect("Failed to clear the delta");
            state
                .set_delta_block(delta.hash, 0)
                .expect("Failed to set the delta");
            let err = state
                .delta_block(repository)
                .await
                .expect_err("a delta under a count of zero fails");
            assert!(err.is_oversized(), "{err}");
        })
        .await;
}

/// A delta of one entry more than `DELTA_MAX_SIZE` holds is `Oversized` from its root, within the
/// tree's `delta_count`, and a small delta within its count loads; each is a list of one hole.
#[tokio::test]
async fn a_delta_over_the_delta_limit_is_oversized() {
    use lore_revision::state::DELTA_MAX_SIZE;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                lore_revision::state::allow_all_repositories(),
            ));
            let entry = size_of::<NodeDelta>() as u64;
            let state = State::new();
            state
                .tree(repository.clone())
                .await
                .expect("Failed to load the tree");

            let over = (DELTA_MAX_SIZE / entry + 1) * entry;
            for (seed, size) in [(1u8, 4 * entry), (2, over)] {
                let delta = Hash::from([seed; 32]);
                store_list_of_one_hole(
                    &repository.immutable_store(),
                    repository.id,
                    Address::zero_context_hash(delta),
                    size,
                )
                .await;
                state
                    .set_delta_block(delta, (size / entry) as usize)
                    .expect("Failed to set the delta");
                let read = state.delta_block(repository.clone()).await;
                if size == over {
                    assert!(matches!(read, Err(ref err) if err.is_oversized()));
                } else {
                    assert_eq!(read.map(|read| read.len() as u64).ok(), Some(size));
                }
            }
        })
        .await;
}

/// Helper to create a Node with specific flags for testing
fn node_with_flags(flags: u16) -> Node {
    Node {
        flags,
        ..Default::default()
    }
}

use lore_revision::change;
use lore_revision::state::Mark;
use lore_revision::state::compute_change_flags;

#[test]
fn returns_none_for_a_node_carrying_no_flags() {
    let node = Node::default();
    let flags = compute_change_flags(&node);
    assert_eq!(flags, change::Flags::None);
}

/// A modification is what a walk measured against its to state, which no node states about
/// itself, so the walk joins it onto the flags the node carries.
#[test]
fn a_nodes_flags_never_state_a_modification() {
    for node in [
        Node::default(),
        node_with_flags(NodeFlags::Staged.bits()),
        node_with_flags(NodeFlags::StagedMergeConflict.bits()),
    ] {
        assert!(!compute_change_flags(&node).contains(change::Flags::Modify));
    }
}

#[test]
fn sets_staged_flag_when_node_is_staged() {
    let node = node_with_flags(NodeFlags::Staged.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::Staged));
}

#[test]
fn sets_merge_flag_when_node_is_staged_merge() {
    let node = node_with_flags(NodeFlags::StagedMerge.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::Merge));
}

#[test]
fn sets_conflict_flag_when_node_is_merge_conflict() {
    let node = node_with_flags(NodeFlags::StagedMergeConflict.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::Conflict));
}

#[test]
fn sets_conflict_resolved_flag_when_node_is_merge_resolved() {
    let node = node_with_flags(NodeFlags::StagedMergeResolved.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::ConflictResolved));
}

#[test]
fn sets_conflict_mine_flag_when_node_is_merge_mine() {
    let node = node_with_flags(NodeFlags::StagedMergeMine.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::ConflictMine));
}

#[test]
fn sets_conflict_theirs_flag_when_node_is_merge_theirs() {
    let node = node_with_flags(NodeFlags::StagedMergeTheirs.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::ConflictTheirs));
}

#[test]
fn combines_multiple_flags() {
    // Node that is staged and also a merge conflict
    let node = node_with_flags(NodeFlags::StagedMergeConflict.bits());
    let flags = compute_change_flags(&node);
    assert!(flags.contains(change::Flags::Staged));
    assert!(flags.contains(change::Flags::Merge));
    assert!(flags.contains(change::Flags::Conflict));
}

#[tokio::test]
async fn deserialize_nonexistent_hash_returns_not_found() {
    use lore_base::types::Hash;

    let (_, mutable_store, execution) = test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();

            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create immutable store");

            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store, mutable_store).with_path(&path),
            ));

            // A non-zero hash that was never written to the store.
            let fake_hash = Hash::from([1u8; 32]);
            let result = State::deserialize(repository, fake_hash).await;

            assert!(result.is_err());
            assert!(
                result.unwrap_err().is_not_found(),
                "expected NotFound for a hash that does not exist in the store"
            );
        }))
        .await
        .expect("Test task failed");
}

/// Run `body` against a fresh in-memory state, inside the execution scope the
/// state edits read their globals from. Nothing here serializes, so the
/// repository needs no write token; its path is a scratch directory, as a
/// provider over it reads its Lore directory.
async fn with_state<F, Fut>(body: F)
where
    F: FnOnce(Arc<RepositoryContext>, Arc<State>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let (_immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let immutable_store = LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store");
            let tempdir = generate_tempdir();
            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store, mutable_store)
                    .with_path(tempdir.path()),
            ));
            body(repository, State::new()).await;
        }))
        .await
        .expect("Test task failed");
}

/// Add a node of `flags` under `parent`, carrying a file id of its own so a move
/// can be shown to keep it.
async fn add_node(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent: NodeID,
    name: &str,
    flags: NodeFlags,
) -> NodeID {
    state
        .node_add(
            repository.clone(),
            parent,
            Node {
                flags: flags.bits(),
                name_hash: hash_string(name),
                address: Address {
                    hash: lore_base::types::Hash::from_u64(7),
                    context: lore_base::types::Context::from(uuid::Uuid::now_v7()),
                },
                ..Default::default()
            },
            name,
        )
        .await
        .unwrap_or_else(|error| panic!("Failed to add node {name}: {error}"))
}

/// The hash comes back from the record the walk read for the child, so it has
/// to be the hash of that child's name, for the same children in the same
/// order as the walk that reports ids alone.
#[tokio::test]
async fn children_with_name_hash_report_the_hash_of_every_child_name() {
    with_state(|repository, state| async move {
        let names = ["first", "second", "third", "fourth"];
        for name in names {
            add_node(&repository, &state, ROOT_NODE, name, NodeFlags::File).await;
        }

        let children = state
            .node_children(repository.clone(), ROOT_NODE)
            .await
            .expect("Failed to walk the children");
        let with_name_hash = state
            .node_children_with_name_hash(repository.clone(), ROOT_NODE)
            .await
            .expect("Failed to walk the children with their name hash");

        assert_eq!(
            with_name_hash
                .iter()
                .map(|&(node, _)| node)
                .collect::<Vec<_>>(),
            children,
            "the children and their order must be what the walk without the hash reports"
        );

        let mut reported: Vec<u64> = with_name_hash.iter().map(|&(_, hash)| hash).collect();
        reported.sort_unstable();
        let mut expected: Vec<u64> = names.iter().map(|name| hash_string(name)).collect();
        expected.sort_unstable();
        assert_eq!(
            reported, expected,
            "every child must report the hash of the name it was added under"
        );
    })
    .await;
}

/// A directory holding more children than one node block takes: the walk
/// reads a run of siblings under one lock on the block they share and takes
/// the next block where the run ends, which a directory inside a single
/// block never reaches.
#[tokio::test]
async fn children_spanning_node_blocks_are_all_reported_with_their_hash() {
    with_state(|repository, state| async move {
        let names: Vec<String> = (0..BLOCK_NODE_COUNT + 64)
            .map(|index| format!("child-{index}"))
            .collect();
        let mut added: Vec<(NodeID, u64)> = Vec::with_capacity(names.len());
        for name in &names {
            let node = add_node(&repository, &state, ROOT_NODE, name, NodeFlags::File).await;
            added.push((node, hash_string(name)));
        }
        assert!(
            state.block_count() > 1,
            "the children must span more than one node block for this to reach the walk \
                 that takes the next one"
        );

        let mut reported = state
            .node_children_with_name_hash(repository.clone(), ROOT_NODE)
            .await
            .expect("Failed to walk the children with their name hash");

        assert_eq!(
            reported.len(),
            added.len(),
            "the walk must report every child, including those past the first block"
        );
        reported.sort_unstable();
        added.sort_unstable();
        assert_eq!(
            reported, added,
            "every child must carry the hash of its own name, whichever block holds it"
        );
    })
    .await;
}

/// Reparenting rewrites the chain the node sat in, and the node it is unlinked from
/// is whichever one points at it: this is the case where that is a sibling rather
/// than the parent, which the parent's own `child` pointer never exercises.
#[tokio::test]
async fn move_node_unlinks_from_the_middle_of_a_sibling_chain() {
    with_state(|repository, state| async move {
        let source = add_node(&repository, &state, ROOT_NODE, "src", NodeFlags::NoFlags).await;
        let destination = add_node(&repository, &state, ROOT_NODE, "dst", NodeFlags::NoFlags).await;
        let first = add_node(&repository, &state, source, "first", NodeFlags::File).await;
        let middle = add_node(&repository, &state, source, "middle", NodeFlags::File).await;
        let last = add_node(&repository, &state, source, "last", NodeFlags::File).await;

        state
            .node_move_staged(
                repository.clone(),
                middle,
                destination,
                ("middle", hash_string("middle")),
                &state.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect("Failed to move the middle child");

        assert_eq!(
            state
                .node_children(repository.clone(), source)
                .await
                .expect("Failed to walk the source chain"),
            vec![last, first],
            "the chain the node left must close over it, keeping its order"
        );
        assert_eq!(
            state
                .node_children(repository.clone(), destination)
                .await
                .expect("Failed to walk the destination chain"),
            vec![middle],
            "the node must be the destination's only child"
        );
        assert_eq!(
            state
                .node(repository.clone(), middle)
                .await
                .expect("Failed to read the moved node")
                .parent,
            destination,
            "the moved node must point at the parent it arrived at"
        );
    })
    .await;
}

/// A move keeps the node: the same slot, the same file id, the same children —
/// which is what makes the record a move rather than a delete and an add. The
/// subtree is recorded as moved with it, since its paths change.
#[tokio::test]
async fn move_node_renames_in_place_and_keeps_identity() {
    with_state(|repository, state| async move {
        let directory =
            add_node(&repository, &state, ROOT_NODE, "before", NodeFlags::NoFlags).await;
        let child = add_node(&repository, &state, directory, "child.bin", NodeFlags::File).await;
        let before = state
            .node(repository.clone(), directory)
            .await
            .expect("Failed to read the directory");
        state
            .node_mark(
                &repository,
                directory,
                Mark::staged_and_dirty(NodeFlags::NoFlags, NodeFlags::NoFlags),
            )
            .await
            .expect("Failed to settle the directory");
        state
            .node_mark(
                &repository,
                child,
                Mark::staged_and_dirty(NodeFlags::NoFlags, NodeFlags::NoFlags),
            )
            .await
            .expect("Failed to settle the child");

        state
            .node_move_staged(
                repository.clone(),
                directory,
                ROOT_NODE,
                ("after", hash_string("after")),
                &state.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect("Failed to rename the directory");

        let after = state
            .node(repository.clone(), directory)
            .await
            .expect("Failed to read the directory back");
        assert_eq!(
            state
                .node_name_clone(repository.clone(), directory)
                .await
                .expect("Failed to read the name"),
            "after",
            "the stored name must be the new one"
        );
        assert_eq!(
            after.name_hash,
            hash_string("after"),
            "the name hash must follow the stored name, which the commit verifier checks"
        );
        assert_eq!(
            after.address.context, before.address.context,
            "the file id must survive the rename"
        );
        assert!(
            after.is_staged_move(),
            "the node must carry the move for the commit to record"
        );
        assert_eq!(
            state
                .node_children(repository.clone(), directory)
                .await
                .expect("Failed to walk the children"),
            vec![child],
            "the children come along without being relinked"
        );
        assert!(
            state
                .node(repository.clone(), child)
                .await
                .expect("Failed to read the child")
                .is_staged_move(),
            "a child's path changed with its parent's, so it is recorded as moved too"
        );
    })
    .await;
}

/// A node whose parent pointer names a directory it is not a child of cannot be
/// unlinked, and the move fails there — after every check has passed and the directory it
/// names was marked. The move itself writes nothing: the node must be where it was, under
/// the name it had, and the chain it really sits in must still be whole. The mark stays,
/// as nothing is undone, and the move is noted unfinished, so a commit counts no change of
/// its own in it.
#[tokio::test]
async fn a_staged_move_that_cannot_unlink_moves_nothing() {
    with_state(|repository, state| async move {
        let source = add_node(&repository, &state, ROOT_NODE, "src", NodeFlags::NoFlags).await;
        let destination = add_node(&repository, &state, ROOT_NODE, "dst", NodeFlags::NoFlags).await;
        let first = add_node(&repository, &state, source, "first.bin", NodeFlags::File).await;
        let second = add_node(&repository, &state, source, "second.bin", NodeFlags::File).await;

        // Point the node at a parent whose chain does not hold it, which is the shape
        // a broken hierarchy takes and the one the unlink refuses to guess at.
        let block = state
            .block(repository.clone(), NodeBlock::index(second))
            .await
            .expect("Failed to read the block");
        block.write_for_tests().node(Node::index(second)).parent = destination;

        let failure = state
            .node_move_staged(
                repository.clone(),
                second,
                ROOT_NODE,
                ("second.bin", hash_string("second.bin")),
                &state.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect_err("a node missing from its parent's chain cannot be moved");
        assert!(
            failure.is_internal(),
            "a node its parent's chain does not hold is a broken hierarchy, got {failure}"
        );
        assert!(
            state.has_unfinished_change(),
            "a move failing after its marks is noted unfinished"
        );

        // Read the links rather than walking them: the fixture's own corruption is
        // what a chain walk refuses, and it is the links this has to pin.
        let source_node = state
            .node(repository.clone(), source)
            .await
            .expect("Failed to read the source");
        let moved_node = state
            .node(repository.clone(), second)
            .await
            .expect("Failed to read the node");
        let destination_node = state
            .node(repository.clone(), destination)
            .await
            .expect("Failed to read the destination");
        assert_eq!(
            source_node.child, second,
            "the chain the node really sits in must still start at it"
        );
        assert_eq!(moved_node.sibling, first, "and must still run through it");
        assert!(
            destination_node.child().is_none(),
            "and the node must not have been linked in anywhere else"
        );
        assert!(
            destination_node.is_staged() && destination_node.is_dirty(),
            "the directory the node names was marked first, and stays marked"
        );
        assert_eq!(
            state
                .node_name_clone(repository.clone(), second)
                .await
                .expect("Failed to read the name"),
            "second.bin",
            "nor renamed on the way to a failure"
        );
    })
    .await;
}

/// The error a refused move gave.
async fn move_failure(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node_id: NodeID,
    destination_parent_id: NodeID,
    dst_name: &str,
) -> StateError {
    state
        .node_move_staged(
            repository.clone(),
            node_id,
            destination_parent_id,
            (dst_name, hash_string(dst_name)),
            &state.moves_permit().await.expect("the moves permit"),
            false,
        )
        .await
        .expect_err("the move must be refused")
}

/// The checks that are about a node's *staging state* rather than the tree's shape. The
/// verb refuses all three before the primitive sees them, so these are what any other
/// `lore-revision` caller gets — and what stops a move recording a path change for a
/// node that is on its way out.
#[tokio::test]
async fn move_node_rejects_a_node_the_revision_is_letting_go() {
    with_state(|repository, state| async move {
        let destination = add_node(&repository, &state, ROOT_NODE, "dst", NodeFlags::NoFlags).await;
        let deleted = add_node(
            &repository,
            &state,
            ROOT_NODE,
            "deleted.bin",
            NodeFlags::File,
        )
        .await;
        let discarded = add_node(
            &repository,
            &state,
            ROOT_NODE,
            "discarded.bin",
            NodeFlags::File,
        )
        .await;
        let doomed_parent =
            add_node(&repository, &state, ROOT_NODE, "doomed", NodeFlags::NoFlags).await;
        let mover = add_node(&repository, &state, ROOT_NODE, "mover.bin", NodeFlags::File).await;

        state
            .node_delete(repository.clone(), deleted)
            .await
            .expect("Failed to stage the deletion");
        state
            .node_delete(repository.clone(), doomed_parent)
            .await
            .expect("Failed to stage the destination's deletion");
        lore_revision::state::node_discard_fused(state.clone(), repository.clone(), discarded)
            .await
            .expect("Failed to discard the node");

        let error = move_failure(&repository, &state, deleted, destination, "deleted.bin").await;
        assert!(
            error.is_invalid_arguments(),
            "a node staged for deletion is leaving the revision, not moving in it: {error}"
        );
        let error =
            move_failure(&repository, &state, discarded, destination, "discarded.bin").await;
        assert!(
            error.is_invalid_arguments(),
            "a discarded node is gone; its slot reads back as an empty directory: {error}"
        );
        let error = move_failure(&repository, &state, mover, doomed_parent, "mover.bin").await;
        assert!(
            error.is_invalid_arguments(),
            "a destination staged for deletion would take the moved node with it: {error}"
        );

        assert_eq!(
            state
                .node(repository.clone(), mover)
                .await
                .expect("Failed to read the node")
                .parent,
            ROOT_NODE,
            "every rejection must leave the node where it was"
        );
        assert!(
            state
                .node_children(repository.clone(), destination)
                .await
                .expect("Failed to walk the destination")
                .is_empty(),
            "and the destination empty"
        );
    })
    .await;
}

/// The rejections that are properties of the tree rather than of one call, each
/// refused before anything is relinked.
#[tokio::test]
async fn move_node_rejects_what_would_break_the_tree() {
    with_state(|repository, state| async move {
        let directory = add_node(&repository, &state, ROOT_NODE, "dir", NodeFlags::NoFlags).await;
        let nested = add_node(&repository, &state, directory, "nested", NodeFlags::NoFlags).await;
        let file = add_node(&repository, &state, ROOT_NODE, "leaf.bin", NodeFlags::File).await;

        let error = move_failure(&repository, &state, ROOT_NODE, directory, "root").await;
        assert!(
            error.is_invalid_arguments(),
            "the root is the revision itself and has no parent to move it under: {error}"
        );
        let error = move_failure(&repository, &state, directory, nested, "dir").await;
        assert!(
            error.is_invalid_arguments(),
            "a node moved into its own subtree takes the subtree out of the tree: {error}"
        );
        let error = move_failure(&repository, &state, directory, directory, "dir").await;
        assert!(
            error.is_invalid_arguments(),
            "and so does a node moved into itself: {error}"
        );
        let error = move_failure(&repository, &state, file, file, "leaf.bin").await;
        assert!(
            error.is_invalid_arguments(),
            "only a directory holds children: {error}"
        );
        let error = move_failure(&repository, &state, file, ROOT_NODE, "leaf.bin").await;
        assert!(
            error.is_invalid_arguments(),
            "a move that changes nothing would record a move the tree never made: {error}"
        );
        let error = move_failure(&repository, &state, file, ROOT_NODE, "with/slash").await;
        assert!(
            error.is_invalid_arguments(),
            "a name the name table would refuse is caught before anything is relinked: {error}"
        );

        assert_eq!(
            state
                .node(repository.clone(), directory)
                .await
                .expect("Failed to read the directory")
                .parent,
            ROOT_NODE,
            "every rejection must leave the tree as it was"
        );
        assert_eq!(
            state
                .node_children(repository.clone(), ROOT_NODE)
                .await
                .expect("Failed to walk the root"),
            vec![file, directory],
            "including the chain a relink would have rewritten"
        );
    })
    .await;
}

/// The name check belongs to the caller, as it does on `node_add`: a batch caller
/// has to hold a name against the tree its whole batch produces, which this cannot
/// see. Two siblings under one name is what the commit's validator refuses.
#[tokio::test]
async fn move_node_leaves_the_name_check_to_the_caller() {
    with_state(|repository, state| async move {
        let destination = add_node(&repository, &state, ROOT_NODE, "dst", NodeFlags::NoFlags).await;
        add_node(
            &repository,
            &state,
            destination,
            "taken.bin",
            NodeFlags::File,
        )
        .await;
        let node_id = add_node(&repository, &state, ROOT_NODE, "taken.bin", NodeFlags::File).await;

        state
            .node_move_staged(
                repository.clone(),
                node_id,
                destination,
                ("taken.bin", hash_string("taken.bin")),
                &state.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect("the primitive moves what it is told to move");

        assert_eq!(
            state
                .node_children(repository.clone(), destination)
                .await
                .expect("Failed to walk the destination")
                .len(),
            2,
            "both children are there under one name, for the caller's check to have \
                 prevented"
        );
    })
    .await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn node_discard_on_a_served_state_asserts() {
    with_state(|repository, state| async move {
        let node = add_node(&repository, &state, ROOT_NODE, "doomed", NodeFlags::File).await;
        state.mark_served();
        let discarded = AssertUnwindSafe(async {
            lore_revision::state::node_discard_fused(state.clone(), repository.clone(), node).await
        })
        .catch_unwind()
        .await;
        assert!(discarded.is_err(), "the discard asserts");
    })
    .await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn node_discard_of_collected_nodes_on_a_served_state_asserts() {
    with_state(|repository, state| async move {
        let node = add_node(&repository, &state, ROOT_NODE, "doomed", NodeFlags::File).await;
        state.mark_served();
        let freed = AssertUnwindSafe(async {
            lore_revision::state::node_discard_free(
                &state,
                &repository,
                &[(node, 0)],
                Vec::new(),
                |_, _| {},
            )
            .await
        })
        .catch_unwind()
        .await;
        assert!(freed.is_err(), "the free asserts");
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_provider_marks_every_state_it_serves() {
    with_state(|repository, state| async move {
        assert!(
            !state.is_served(),
            "no State is served before a provider takes it"
        );
        let fs = lore_revision::fs::fuse::filesystem::FuseFilesystem::new(
            repository.clone(),
            state.clone(),
            lore_revision::fs::fuse::attr::AttrContext {
                uid: 1000,
                gid: 1000,
                blksize: 1 << 17,
                base_time: 1_700_000_000_000,
            },
        )
        .await
        .expect("provider construction");
        assert!(fs.state().is_served(), "the State the provider serves");
        assert!(
            state.is_served(),
            "the zero revision is served as the caller's own State"
        );

        let next = State::new();
        fs.publish(next.clone(), repository.clone(), None, None);
        assert!(next.is_served(), "a published State is served");
    })
    .await;
}

mod single_file_compare_result_tests {
    use std::path::Path;
    use std::sync::Arc;

    use lore_base::types::Address;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::change;
    use lore_revision::change::FileAction;
    use lore_revision::change::NodeChange;
    use lore_revision::change::NodeChangeState;
    use lore_revision::node::INVALID_NODE;
    use lore_revision::node::NodeFlags;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::state::SingleFileCompareResult;
    use lore_revision::state::State;
    use lore_revision::state::detect_and_coalesce_moves;
    use lore_revision::util::path::RelativePath;
    use lore_storage::local::immutable_store;
    use lore_storage::local::mutable_store;

    use crate::state::repository_tests::default_repository_creation_args;

    #[test]
    fn debug_format_displays_variant_names() {
        assert_eq!(
            format!("{:?}", SingleFileCompareResult::Unmodified),
            "Unmodified"
        );
        assert_eq!(
            format!("{:?}", SingleFileCompareResult::Modified),
            "Modified"
        );
        assert_eq!(format!("{:?}", SingleFileCompareResult::NewFile), "NewFile");
        assert_eq!(
            format!("{:?}", SingleFileCompareResult::TypeChangedToFile),
            "TypeChangedToFile"
        );
        assert_eq!(
            format!("{:?}", SingleFileCompareResult::TypeChangedToDirectory),
            "TypeChangedToDirectory"
        );
    }

    fn make_change_state(
        repository: Arc<RepositoryContext>,
        context: Context,
        path: &str,
    ) -> NodeChangeState {
        NodeChangeState {
            mapping: lore_revision::state::NodeMapping {
                repository,
                state: State::new(),
                path: RelativePath::new_from_initial_path(path).unwrap_or_default(),
                node: INVALID_NODE,
            },
            observed: None,
            mode: 0,
            flags: NodeFlags::NoFlags,
            address: Address {
                hash: Hash::default(),
                context,
            },
        }
    }

    /// Both sides stand where the change does, as a walk leaves them: coalescing a delete and an
    /// add into a move carries the delete side across, and the source it reports comes from there.
    fn make_change(
        repository: Arc<RepositoryContext>,
        action: FileAction,
        path: &str,
        from_context: Context,
        to_context: Context,
    ) -> NodeChange {
        NodeChange {
            action,
            flags: change::Flags::None,
            from: make_change_state(repository.clone(), from_context, path),
            to: make_change_state(repository, to_context, path),
        }
    }

    /// A mount of the repository `link_repository` names, added or deleted at `path`.
    fn make_link_change(
        repository: Arc<RepositoryContext>,
        action: FileAction,
        path: &str,
        link_repository: Context,
    ) -> NodeChange {
        let mut change = if action == FileAction::Delete {
            make_change(
                repository,
                action,
                path,
                link_repository,
                Context::default(),
            )
        } else {
            make_change(
                repository,
                action,
                path,
                Context::default(),
                link_repository,
            )
        };
        change.from.flags = NodeFlags::Link;
        change.to.flags = NodeFlags::Link;
        change
    }

    /// Create a Context from a u128 value for testing
    fn context_from_u128(value: u128) -> Context {
        Context::from(value.to_ne_bytes())
    }

    #[tokio::test]
    async fn empty_changes_remains_empty() {
        let mut changes: Vec<NodeChange> = vec![];
        detect_and_coalesce_moves(&mut changes);
        assert!(changes.is_empty());
    }

    /// Create a test repository context
    async fn new_test_context() -> Arc<RepositoryContext> {
        let immutable = immutable_store::LocalImmutableStore::new(
            None,
            immutable_store::ImmutableStoreSettings::default(),
        )
        .await
        .expect("Failed to create store");
        let mutable = Arc::new(
            mutable_store::LocalMutableStore::new(
                None::<&Path>,
                lore_storage::MutableStoreSettings::default(),
                immutable.clone(),
            )
            .await
            .expect("Failed to create store"),
        );
        Arc::new(RepositoryContext::new(default_repository_creation_args(
            immutable, mutable,
        )))
    }

    #[tokio::test]
    async fn single_add_remains_unchanged() {
        let repo = new_test_context().await;
        let ctx = context_from_u128(1);
        let mut changes = vec![make_change(
            repo,
            FileAction::Add,
            "new_file.txt",
            Context::default(),
            ctx,
        )];

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, FileAction::Add);
        assert_eq!(changes[0].path().as_str(), "new_file.txt");
    }

    #[tokio::test]
    async fn single_delete_remains_unchanged() {
        let repo = new_test_context().await;
        let ctx = context_from_u128(1);
        let mut changes = vec![make_change(
            repo,
            FileAction::Delete,
            "deleted_file.txt",
            ctx,
            Context::default(),
        )];

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, FileAction::Delete);
        assert_eq!(changes[0].path().as_str(), "deleted_file.txt");
    }

    #[tokio::test]
    async fn matching_add_delete_coalesced_to_move() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(42);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old/path.txt",
                file_id,
                Context::default(),
            ),
            make_change(
                repo,
                FileAction::Add,
                "new/path.txt",
                Context::default(),
                file_id,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Should have exactly one move change
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, FileAction::Move);
        assert_eq!(changes[0].path().as_str(), "new/path.txt");
        assert_eq!(
            changes[0].move_source().map(|p| p.as_str()),
            Some("old/path.txt")
        );
    }

    #[tokio::test]
    async fn mounts_of_one_repository_stay_separate_add_and_delete() {
        let repo = new_test_context().await;
        let link_repository = context_from_u128(42);

        let mut changes = vec![
            make_link_change(
                repo.clone(),
                FileAction::Delete,
                "vendor/part",
                link_repository,
            ),
            make_link_change(repo, FileAction::Add, "vendor/whole", link_repository),
        ];

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].action, FileAction::Delete);
        assert_eq!(changes[0].path().as_str(), "vendor/part");
        assert_eq!(changes[1].action, FileAction::Add);
        assert_eq!(changes[1].path().as_str(), "vendor/whole");
        assert!(changes.iter().all(|change| change.move_source().is_none()));
    }

    #[tokio::test]
    async fn multiple_independent_moves_coalesced() {
        let repo = new_test_context().await;
        let file_id_1 = context_from_u128(1);
        let file_id_2 = context_from_u128(2);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old/file1.txt",
                file_id_1,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old/file2.txt",
                file_id_2,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Add,
                "new/file1.txt",
                Context::default(),
                file_id_1,
            ),
            make_change(
                repo,
                FileAction::Add,
                "new/file2.txt",
                Context::default(),
                file_id_2,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Should have exactly two move changes
        assert_eq!(changes.len(), 2);

        // Both should be moves
        assert!(changes.iter().all(|c| c.action == FileAction::Move));

        // Both should have from_path set
        assert!(changes.iter().all(|c| c.move_source().is_some()));
    }

    /// Deletes and adds sharing one identity pair in the order they stand, each pair once, and
    /// one left without a partner is left as it is.
    #[tokio::test]
    async fn changes_sharing_an_identity_pair_in_order() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(7);
        let delete = |path: &str| {
            make_change(
                repo.clone(),
                FileAction::Delete,
                path,
                file_id,
                Context::default(),
            )
        };
        let add = |path: &str| {
            make_change(
                repo.clone(),
                FileAction::Add,
                path,
                Context::default(),
                file_id,
            )
        };
        let mut changes = vec![
            delete("a/first.txt"),
            delete("a/second.txt"),
            add("b/first.txt"),
            delete("a/third.txt"),
            add("b/second.txt"),
        ];

        detect_and_coalesce_moves(&mut changes);

        let summary: Vec<(FileAction, &str, Option<&str>)> = changes
            .iter()
            .map(|change| {
                (
                    change.action,
                    change.path().as_str(),
                    change.move_source().map(RelativePath::as_str),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (FileAction::Move, "b/first.txt", Some("a/first.txt")),
                (FileAction::Delete, "a/third.txt", None),
                (FileAction::Move, "b/second.txt", Some("a/second.txt")),
            ]
        );
    }

    #[tokio::test]
    async fn unmatched_add_and_delete_remain_unchanged() {
        let repo = new_test_context().await;
        let file_id_1 = context_from_u128(1);
        let file_id_2 = context_from_u128(2);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "deleted.txt",
                file_id_1,
                Context::default(),
            ),
            make_change(
                repo,
                FileAction::Add,
                "added.txt",
                Context::default(),
                file_id_2,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Both should remain as they don't share context
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().any(|c| c.action == FileAction::Delete));
        assert!(changes.iter().any(|c| c.action == FileAction::Add));
    }

    #[tokio::test]
    async fn zero_context_not_matched() {
        let repo = new_test_context().await;
        let zero_ctx = Context::default();

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "deleted.txt",
                zero_ctx,
                zero_ctx,
            ),
            make_change(repo, FileAction::Add, "added.txt", zero_ctx, zero_ctx),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Should remain unchanged since zero context is ignored
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().any(|c| c.action == FileAction::Delete));
        assert!(changes.iter().any(|c| c.action == FileAction::Add));
    }

    #[tokio::test]
    async fn keep_changes_not_affected() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(1);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Keep,
                "modified.txt",
                file_id,
                file_id,
            ),
            make_change(
                repo,
                FileAction::Delete,
                "old.txt",
                file_id,
                Context::default(),
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Keep should remain, delete should remain (no matching add)
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().any(|c| c.action == FileAction::Keep));
        assert!(changes.iter().any(|c| c.action == FileAction::Delete));
    }

    #[tokio::test]
    async fn mixed_changes_only_moves_coalesced() {
        let repo = new_test_context().await;
        let move_file_id = context_from_u128(1);
        let keep_file_id = context_from_u128(2);
        let delete_file_id = context_from_u128(3);
        let add_file_id = context_from_u128(4);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "moved_from.txt",
                move_file_id,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Keep,
                "kept.txt",
                keep_file_id,
                keep_file_id,
            ),
            make_change(
                repo.clone(),
                FileAction::Delete,
                "truly_deleted.txt",
                delete_file_id,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Add,
                "moved_to.txt",
                Context::default(),
                move_file_id,
            ),
            make_change(
                repo,
                FileAction::Add,
                "truly_added.txt",
                Context::default(),
                add_file_id,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        // Should have 4 changes: 1 move, 1 keep, 1 delete, 1 add
        assert_eq!(changes.len(), 4);
        assert_eq!(
            changes
                .iter()
                .filter(|c| c.action == FileAction::Move)
                .count(),
            1
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| c.action == FileAction::Keep)
                .count(),
            1
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| c.action == FileAction::Delete)
                .count(),
            1
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| c.action == FileAction::Add)
                .count(),
            1
        );

        // The move should have correct from_path
        let move_change = changes
            .iter()
            .find(|c| c.action == FileAction::Move)
            .unwrap();
        assert_eq!(move_change.path().as_str(), "moved_to.txt");
        assert_eq!(
            move_change.move_source().map(|p| p.as_str()),
            Some("moved_from.txt")
        );
    }

    /// Dropping the folded delete leaves the changes around it where they were, which a caller
    /// that does not sort afterwards reports in the order the walk found them.
    #[tokio::test]
    async fn changes_not_folded_into_a_move_keep_their_order() {
        let repo = new_test_context().await;
        let moved = context_from_u128(1);
        let kept_first = context_from_u128(2);
        let kept_last = context_from_u128(3);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Keep,
                "first.txt",
                kept_first,
                kept_first,
            ),
            make_change(
                repo.clone(),
                FileAction::Delete,
                "moved_from.txt",
                moved,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Keep,
                "last.txt",
                kept_last,
                kept_last,
            ),
            make_change(
                repo,
                FileAction::Add,
                "moved_to.txt",
                Context::default(),
                moved,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(
            changes
                .iter()
                .map(|c| c.path().as_str())
                .collect::<Vec<_>>(),
            vec!["first.txt", "last.txt", "moved_to.txt"],
        );
    }

    #[tokio::test]
    async fn from_state_copied_from_delete_to_move() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(42);

        let mut delete_change = make_change(
            repo.clone(),
            FileAction::Delete,
            "old/path.txt",
            file_id,
            Context::default(),
        );
        // Set a specific from address hash to verify it's copied
        delete_change.from.address.hash = Hash::from_u64(12345);

        let mut changes = vec![
            delete_change,
            make_change(
                repo,
                FileAction::Add,
                "new/path.txt",
                Context::default(),
                file_id,
            ),
        ];

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, FileAction::Move);
        // The from state should have been copied from the delete
        // Verify that the from address was copied (using the hash we set)
        assert_eq!(changes[0].from.address.hash, Hash::from_u64(12345));
        // Also verify the file_id (context) is preserved in the from state
        assert_eq!(changes[0].from.address.context, file_id);
    }

    /// A move states what became of the content as well as of the location, so one standing at
    /// content its source did not hold states a modification and one standing at the same content
    /// states none.
    #[tokio::test]
    async fn a_coalesced_move_states_whether_the_content_changed() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(43);

        let mut carried = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old.txt",
                file_id,
                Context::default(),
            ),
            make_change(
                repo.clone(),
                FileAction::Add,
                "new.txt",
                Context::default(),
                file_id,
            ),
        ];
        detect_and_coalesce_moves(&mut carried);
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].action, FileAction::Move);
        assert!(
            !carried[0].flags.contains(change::Flags::Modify),
            "a move carrying the content its source held states no modification"
        );

        let mut edited = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old.txt",
                file_id,
                Context::default(),
            ),
            make_change(
                repo,
                FileAction::Add,
                "new.txt",
                Context::default(),
                file_id,
            ),
        ];
        edited[1].to.address.hash = Hash::from_u64(99);
        detect_and_coalesce_moves(&mut edited);
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].action, FileAction::Move);
        assert!(
            edited[0].flags.contains(change::Flags::Modify),
            "a move carrying content its source did not hold states a modification"
        );
    }

    /// The executable bit is part of what a file is, so a move that changes it is a modification
    /// even where every byte of the content stands, as a paired walk reports one.
    #[tokio::test]
    async fn a_coalesced_move_states_a_mode_change_as_a_modification() {
        let repo = new_test_context().await;
        let file_id = context_from_u128(44);

        let mut changes = vec![
            make_change(
                repo.clone(),
                FileAction::Delete,
                "old.txt",
                file_id,
                Context::default(),
            ),
            make_change(
                repo,
                FileAction::Add,
                "new.txt",
                Context::default(),
                file_id,
            ),
        ];
        changes[1].to.mode = lore_revision::node::NodeFileMode::Executable.bits();

        detect_and_coalesce_moves(&mut changes);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, FileAction::Move);
        assert_eq!(
            changes[0].from.address.hash, changes[0].to.address.hash,
            "the content is meant to stand, so only the mode answers for the modification"
        );
        assert!(changes[0].flags.contains(change::Flags::Modify));
    }
}

/// Tests for `is_file_modified` against objects whose stored fragmentation is not the one
/// the current chunker would produce — here multiple 64 KiB chunks. Replaying the stored
/// list is the only comparison that holds, since a commit may reuse a previous
/// fragmentation and the stored hash is then a function of that history too.
mod is_file_modified_chunking_compat {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::future::Future;
    use std::path::PathBuf;
    use std::sync::Arc;

    use bytes::Bytes;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Address;
    use lore_base::types::Context;
    use lore_base::types::Fragment;
    use lore_base::types::FragmentFlags;
    use lore_base::types::FragmentReference;
    use lore_base::types::Hash;
    use lore_revision::immutable;
    use lore_revision::node::Node;
    use lore_revision::node::NodeFlags;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::state::file_modification;
    use lore_revision::util::path::RelativePath;
    use rand::Rng;
    use zerocopy::IntoBytes;

    use crate::helper::*;

    /// Store raw content chunks and a fragment list that references them,
    /// returning the root address whose hash is the hash of the fragment list
    /// payload. This simulates content that was written under the old 64 KiB
    /// chunking threshold.
    async fn store_as_legacy_chunks(
        repository: &Arc<RepositoryContext>,
        context: Context,
        content: &[u8],
        chunk_size: usize,
    ) -> Address {
        let chunks: Vec<&[u8]> = content.chunks(chunk_size).collect();

        // Store each chunk as a raw fragment
        let mut refs = Vec::with_capacity(chunks.len());
        let mut offset: u64 = 0;
        for chunk in &chunks {
            let chunk_bytes = Bytes::copy_from_slice(chunk);
            let hash = Hash::hash_buffer(chunk);
            let address = Address { hash, context };
            let fragment = Fragment {
                flags: FragmentFlags::PayloadStoredLocal.bits(),
                size_payload: chunk.len() as u32,
                size_content: chunk.len() as u64,
            };
            immutable::store_raw(
                repository.clone(),
                address,
                fragment,
                chunk_bytes,
                true,
                false,
            )
            .await
            .expect("Failed to store chunk fragment");

            refs.push(FragmentReference {
                hash,
                offset_content: offset,
            });
            offset += chunk.len() as u64;
        }

        // Serialize the fragment reference list to bytes
        let list_bytes: Vec<u8> = refs.as_slice().as_bytes().to_vec();
        let list_bytes = Bytes::from(list_bytes);
        let list_hash = Hash::hash_buffer(list_bytes.as_ref());

        // Store the fragment list with PayloadFragmented flag
        let list_address = Address {
            hash: list_hash,
            context,
        };
        let list_fragment = Fragment {
            flags: FragmentFlags::PayloadStoredLocal.bits()
                | FragmentFlags::PayloadFragmented.bits(),
            size_payload: list_bytes.len() as u32,
            size_content: content.len() as u64,
        };
        immutable::store_raw(
            repository.clone(),
            list_address,
            list_fragment,
            list_bytes,
            true,
            false,
        )
        .await
        .expect("Failed to store fragment list");

        list_address
    }

    /// Runs `body` on a repository rooted in a fresh temporary directory, inside the
    /// execution context the store operations read.
    ///
    /// The directory outlives `body`, which is what lets it write the files to hash.
    /// The content a file the test wrote holds, for exercising the storage comparison directly.
    /// Logic outside the provider names no file; these tests are the comparison's own.
    fn file_content(path: &std::path::Path) -> lore_storage::ContentSource<'_> {
        lore_storage::ContentSource::file(path)
    }

    /// An operation on the repository, which is what every caller compares a file through.
    async fn working_operation(
        repository: &Arc<RepositoryContext>,
    ) -> Arc<lore_revision::fs::filesystem_provider::InstanceOperationImpl> {
        repository
            .file_system()
            .begin_operation()
            .await
            .expect("beginning an operation")
    }

    async fn on_a_repository<Body, Run>(body: Body)
    where
        Body: FnOnce(Arc<RepositoryContext>, PathBuf, Context) -> Run,
        Run: Future<Output = ()>,
    {
        let tempdir = generate_tempdir();
        let dir = tempdir.path().to_path_buf();

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        LORE_CONTEXT
            .scope(execution, async move {
                let context: Context = rand::random();
                let repository = Arc::new(RepositoryContext::new(
                    default_repository_creation_args(immutable_store, mutable_store)
                        .with_path(dir.as_path())
                        .with_id(rand::random()),
                ));

                body(repository, dir, context).await;
            })
            .await;
    }

    /// `size` bytes of random content, which no chunker collapses into fewer chunks than
    /// the sizes it is stored under.
    fn random_content(size: usize) -> Vec<u8> {
        let mut rng = rand::rng();
        (0..size).map(|_| rng.random_range(0..=255u8)).collect()
    }

    /// A buffer hash is tried first for a file this size and misses here, because the stored
    /// object is a list no buffer hash can equal. The miss settles nothing, so the stored
    /// list is walked and recognises the content.
    #[tokio::test]
    async fn a_buffer_hash_miss_falls_through_to_the_stored_list() {
        on_a_repository(|repository, dir, context| async move {
            let size = 128 * 1024;
            let content = random_content(size);
            let address = store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;
            let path = dir.join("small.bin");
            std::fs::write(&path, &content).expect("Failed to write small file");

            assert_ne!(
                Hash::hash_buffer(&content),
                address.hash,
                "a buffer hash cannot equal a fragment list hash"
            );
            assert_eq!(
                immutable::file_matches(
                    repository.clone(),
                    address,
                    Some(size),
                    &file_content(&path),
                    &lore_storage::ContentHashes::default(),
                )
                .await
                .expect("Failed to compare small file"),
                lore_storage::FileMatch::Match,
                "the stored list holds this content whatever the buffer hash says"
            );
        })
        .await;
    }

    /// The fall-through walks the stored list rather than assuming the buffer hash miss was
    /// the answer, so it still reports a small file whose content really did change.
    #[tokio::test]
    async fn a_modified_small_file_differs_through_the_stored_list() {
        on_a_repository(|repository, dir, context| async move {
            let size = 128 * 1024;
            let content = random_content(size);
            let address = store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;

            let mut modified = content.clone();
            modified[size / 2] ^= 0xff;
            let path = dir.join("small.bin");
            std::fs::write(&path, &modified).expect("Failed to write small file");

            assert_eq!(
                immutable::file_matches(
                    repository.clone(),
                    address,
                    Some(size),
                    &file_content(&path),
                    &lore_storage::ContentHashes::default(),
                )
                .await
                .expect("Failed to compare small file"),
                lore_storage::FileMatch::Differs,
            );
        })
        .await;
    }

    /// A clone into a directory of existing files starts with an empty store, so there is no
    /// stored fragmentation to measure the file against. Hashing it under the current
    /// chunking is what recognises it, reading nothing but the file.
    #[tokio::test]
    async fn a_large_file_is_recognised_with_nothing_in_the_store() {
        on_a_repository(|repository, dir, context| async move {
            let size = 1_234_567;
            let content = random_content(size);
            let path = dir.join("large.bin");
            std::fs::write(&path, &content).expect("Failed to write large file");

            let (address, _) = immutable::write_from_file(
                repository.clone(),
                &lore_storage::ContentSource::file(path.as_path()),
                context,
                lore_storage::WriteOptions::default().no_remote_write(),
            )
            .await
            .expect("Failed to store large file");

            let (empty_immutable, empty_mutable, _) =
                test_store_create().await.expect("Failed to create stores");
            let empty = Arc::new(RepositoryContext::new(
                default_repository_creation_args(empty_immutable, empty_mutable)
                    .with_path(dir.as_path())
                    .with_id(rand::random()),
            ));

            assert_eq!(
                immutable::file_matches(
                    empty,
                    address,
                    Some(size),
                    &file_content(&path),
                    &lore_storage::ContentHashes::default(),
                )
                .await
                .expect("Failed to compare large file"),
                lore_storage::FileMatch::Match,
                "the current chunking reproduces the address it was stored under"
            );
        })
        .await;
    }

    /// Above the threshold the file is measured against the stored object's own chunking,
    /// which is what settles a difference without reading any stored content.
    #[tokio::test]
    async fn a_modified_large_file_differs_against_the_stored_chunking() {
        on_a_repository(|repository, dir, context| async move {
            let size = 640 * 1024;
            let content = random_content(size);
            let address = store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;

            let mut modified = content.clone();
            modified[size / 2] ^= 0xff;
            let path = dir.join("large.bin");
            std::fs::write(&path, &modified).expect("Failed to write large file");

            assert_eq!(
                immutable::file_matches(
                    repository.clone(),
                    address,
                    Some(size),
                    &file_content(&path),
                    &lore_storage::ContentHashes::default(),
                )
                .await
                .expect("Failed to compare large file"),
                lore_storage::FileMatch::Differs,
            );
        })
        .await;
    }

    /// The verdict has to reach `is_file_modified`, which is the caller that would otherwise
    /// read the whole stored object to reach the same answer.
    #[tokio::test]
    async fn a_modified_fragmented_file_is_reported_modified() {
        on_a_repository(|repository, dir, context| async move {
            let size = 640 * 1024;
            let content = random_content(size);
            let address = store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;

            let mut modified = content.clone();
            modified[size / 2] ^= 0xff;
            let path = dir.join("large.bin");
            std::fs::write(&path, &modified).expect("Failed to write large file");

            let metadata = std::fs::metadata(&path).expect("Failed to get metadata");
            let (mtime, file_size) = (
                lore_revision::util::fs::file_mtime(&metadata),
                metadata.len(),
            );
            let node = Node {
                flags: NodeFlags::File.bits(),
                size: size as u64,
                address,
                ..Default::default()
            };

            let is_modified = file_modification(
                repository.clone(),
                &node,
                mtime,
                file_size,
                &RelativePath::new_from_initial_path("large.bin").unwrap(),
                true,
                working_operation(&repository).await.as_ref(),
                &lore_storage::ContentHashes::default(),
            )
            .await
            .expect("file_modification failed")
            .is_modified();

            assert!(is_modified, "a file with one byte changed is modified");
        })
        .await;
    }

    /// 128 KiB file stored as two 64 KiB chunks under the old strategy, unmodified on disk.
    /// Under the current threshold one fragment would cover it, so the buffer hash misses and
    /// the stored list is what recognises the content.
    #[tokio::test]
    async fn unmodified_128k_file_with_legacy_two_chunk_fragmentation() {
        on_a_repository(|repository, dir, context| async move {
            let content_size = 128 * 1024;
            let content = random_content(content_size);
            let root_address =
                store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;

            let file_path = dir.join("test_file_128k.bin");
            std::fs::write(&file_path, &content).expect("Failed to write test file");

            let metadata = std::fs::metadata(&file_path).expect("Failed to get metadata");
            let relative_path = RelativePath::new_from_initial_path("test_file_128k.bin").unwrap();
            let node = Node {
                flags: NodeFlags::File.bits(),
                size: content_size as u64,
                address: root_address,
                ..Default::default()
            };

            let (mtime, size) = (lore_revision::util::fs::file_mtime(&metadata), metadata.len());
            let modified =
                file_modification(
                    repository.clone(),
                    &node,
                    mtime,
                    size,
                    &relative_path,
                    true,
                    working_operation(&repository).await.as_ref(),
                &lore_storage::ContentHashes::default(),
                )
                    .await
                    .expect("file_modification failed")
            .is_modified();

            assert!(
                !modified,
                "128 KiB file with legacy two-chunk fragmentation should NOT be detected as modified"
            );
        })
        .await;
    }

    /// 640 KiB file stored as ten 64 KiB chunks. Each chunk is validated against the stored
    /// list individually, so the file is recognised without reading any stored content.
    #[tokio::test]
    async fn unmodified_640k_file_reuses_previous_chunk_fragmentation() {
        on_a_repository(|repository, dir, context| async move {
            let content_size = 640 * 1024;
            let content = random_content(content_size);
            let root_address =
                store_as_legacy_chunks(&repository, context, &content, 64 * 1024).await;

            let file_path = dir.join("test_file_640k.bin");
            std::fs::write(&file_path, &content).expect("Failed to write test file");

            let metadata = std::fs::metadata(&file_path).expect("Failed to get metadata");
            let relative_path = RelativePath::new_from_initial_path("test_file_640k.bin").unwrap();
            let node = Node {
                flags: NodeFlags::File.bits(),
                size: content_size as u64,
                address: root_address,
                ..Default::default()
            };

            let (mtime, size) = (lore_revision::util::fs::file_mtime(&metadata), metadata.len());
            let modified =
                file_modification(
                    repository.clone(),
                    &node,
                    mtime,
                    size,
                    &relative_path,
                    true,
                    working_operation(&repository).await.as_ref(),
                &lore_storage::ContentHashes::default(),
                )
                    .await
                    .expect("file_modification failed")
            .is_modified();

            assert!(
                !modified,
                "640 KiB file with legacy ten-chunk fragmentation should NOT be detected as modified"
            );
        })
        .await;
    }
}

mod block_single_flight {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::runtime;
    use lore_base::types::Address;
    use lore_base::types::Context;
    use lore_base::types::Fragment;
    use lore_base::types::Hash;
    use lore_base::types::Partition;
    use lore_base::types::TypedBytes;
    use lore_revision::immutable;
    use lore_revision::immutable::ReadFromImmutable;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::nametable::NameTable;
    use lore_revision::node::BLOCK_NODE_COUNT;
    use lore_revision::node::Node;
    use lore_revision::node::NodeBlock;
    use lore_revision::node::NodeFileMetadata;
    use lore_revision::node::NodeFileMetadataBlock;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::node::node_to_file_metadata;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::repository::RepositoryWriteToken;
    use lore_revision::state::MAX_CHECKED_FILE_METADATA_BLOCKS;
    use lore_revision::state::State;
    use lore_revision::state::StateData;
    use lore_revision::state::Tree;
    use lore_storage::ImmutableStore;
    use lore_storage::MutableStore;
    use lore_storage::StoreError;
    use lore_storage::StoreGetData;
    use lore_storage::StoreMatchResult;
    use lore_storage::StoreObliterateStats;
    use lore_storage::hash::hash_string;
    use lore_storage::immutable_store::CopyBehavior;
    use lore_storage::local::immutable_store::LocalImmutableStore;

    use crate::state::repository_tests::RepositoryContextCreationArgsExt;
    use crate::state::repository_tests::TempDir;
    use crate::state::repository_tests::default_repository_creation_args;
    use crate::state::repository_tests::generate_tempdir;
    use crate::state::repository_tests::setup_test_execution;
    use crate::state::repository_tests::test_store_create;

    /// Tasks per burst. Large enough that a store read per task is unmistakable
    /// next to the handful the state needs whatever the concurrency.
    const BURST: usize = 32;

    /// How long each payload read is held open. Every task in a burst arrives
    /// inside this window, so a state that does not gate its block reads does
    /// them all, rather than losing a race it would usually win by accident.
    const READ_DELAY: Duration = Duration::from_millis(50);

    /// The most a block lookup's future may hold: the resident check and the box its load is in.
    /// A load held inline takes kilobytes.
    const LOOKUP_FUTURE_BUDGET: usize = 256;

    /// Counts the payload reads reaching the store underneath, per address, and
    /// paces them.
    pub(crate) struct CountingStore {
        inner: Arc<dyn ImmutableStore>,
        reads: Mutex<BTreeMap<Address, u32>>,
    }

    impl CountingStore {
        fn take_reads(&self) -> BTreeMap<Address, u32> {
            std::mem::take(&mut *self.reads.lock().expect("Read counter poisoned"))
        }
    }

    impl std::fmt::Debug for CountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "CountingStore")
        }
    }

    #[async_trait]
    impl ImmutableStore for CountingStore {
        /// Joins the claim of the store this one wraps.
        async fn hold_for_command(
            self: std::sync::Arc<Self>,
        ) -> std::result::Result<
            Option<lore_storage::local::store_lock::StoreGuard>,
            lore_storage::StoreError,
        > {
            lore_storage::ImmutableStore::hold_for_command(self.inner.clone()).await
        }

        async fn get(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
        ) -> Result<StoreGetData, StoreError> {
            *self
                .reads
                .lock()
                .expect("Read counter poisoned")
                .entry(address)
                .or_default() += 1;
            tokio::time::sleep(READ_DELAY).await;
            self.inner.clone().get(partition, address).await
        }

        async fn get_metadata(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
        ) -> Result<StoreGetData, StoreError> {
            self.inner.clone().get_metadata(partition, address).await
        }

        async fn query(
            self: Arc<Self>,
            partition: Partition,
            addresses: &[Address],
            results: &mut [StoreMatchResult],
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .query(partition, addresses, results)
                .await
        }

        async fn put(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
            fragment: Fragment,
            payload: Option<Bytes>,
            force: bool,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .put(partition, address, fragment, payload, force)
                .await
        }

        async fn obliterate(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
            stats: Arc<StoreObliterateStats>,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .obliterate(partition, address, stats)
                .await
        }

        async fn evict(
            self: Arc<Self>,
            max_capacity: usize,
            sync_data: bool,
            sink: Option<lore_storage::gc_event::GcEventSinkRef>,
        ) -> Result<usize, StoreError> {
            self.inner
                .clone()
                .evict(max_capacity, sync_data, sink)
                .await
        }

        async fn compact(
            self: Arc<Self>,
            max_size: usize,
            at: Option<usize>,
            sync_data: bool,
            sink: Option<lore_storage::gc_event::GcEventSinkRef>,
        ) -> Result<Option<usize>, StoreError> {
            self.inner
                .clone()
                .compact(max_size, at, sync_data, sink)
                .await
        }

        async fn compact_resume_at(self: Arc<Self>) -> Option<usize> {
            self.inner.clone().compact_resume_at().await
        }

        fn max_query_batch(&self) -> Option<usize> {
            self.inner.max_query_batch()
        }

        async fn flush(
            self: Arc<Self>,
            options: lore_storage::FlushOptions,
        ) -> Result<(), StoreError> {
            self.inner.clone().flush(options).await
        }

        async fn verify(self: Arc<Self>, heal: bool) -> Result<(), StoreError> {
            self.inner.clone().verify(heal).await
        }

        async fn copy(
            self: Arc<Self>,
            source_partition: Partition,
            source_address: Address,
            destination_partition: Partition,
            destination_context: Context,
            behavior: CopyBehavior,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .copy(
                    source_partition,
                    source_address,
                    destination_partition,
                    destination_context,
                    behavior,
                )
                .await
        }
    }

    /// A repository over a counting store, and a state written into it carrying
    /// one node block and one file metadata block.
    pub(crate) struct Seed {
        _tempdir: TempDir,
        pub(crate) store: Arc<CountingStore>,
        pub(crate) repository: Arc<RepositoryContext>,
        pub(crate) signature: Hash,
        block_index: usize,
        /// Store address of the node block, so a burst can be held to reading
        /// that address once rather than to a total that says nothing about
        /// which block was read.
        node_block: Address,
        /// Store address of the file metadata block.
        metadata_block: Address,
        /// Store address of the file metadata block address list.
        pub(crate) metadata_list: Address,
        /// Store address of the node block address list.
        pub(crate) node_list: Address,
    }

    /// Store address of block `block_index` in the address list rooted at `list`.
    async fn block_address(
        repository: &Arc<RepositoryContext>,
        list: Hash,
        block_index: usize,
    ) -> Address {
        let bytes = immutable::read(
            repository.clone(),
            Address::zero_context_hash(list),
            None,
            immutable::read_options_from_repository(repository),
        )
        .await
        .expect("Failed to read a block address list");
        Address::zero_context_hash(bytes.as_type_slice::<Hash>()[block_index])
    }

    pub(crate) async fn seeded_repository(mutable_store: Arc<dyn MutableStore>) -> Seed {
        let tempdir = generate_tempdir();
        let path = tempdir.to_path_buf();

        let store = Arc::new(CountingStore {
            inner: LocalImmutableStore::new(
                None,
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await
            .expect("Failed to create store"),
            reads: Mutex::default(),
        });

        let write_token = RepositoryWriteToken::acquire(path.as_path()).await;
        let repository = Arc::new(
            RepositoryContext::new(
                default_repository_creation_args(store.clone(), mutable_store).with_path(&path),
            )
            .with_write_token(write_token.share()),
        );

        let state = State::new();
        let node = state
            .node_add(
                repository.clone(),
                ROOT_NODE,
                Node {
                    name_hash: hash_string("first"),
                    ..Default::default()
                },
                "first",
            )
            .await
            .expect("Failed to add a node");

        let metadata_node = node_to_file_metadata(node);
        let block_index = NodeFileMetadataBlock::index(metadata_node);
        let metadata_block = state
            .block_file_metadata(repository.clone(), block_index)
            .await
            .expect("Failed to read the file metadata block");
        {
            let mut writer = metadata_block.write();
            writer.node(NodeFileMetadata::index(metadata_node)).metadata = Hash::from_u64(9);
            writer.mark_dirty();
        }
        state.block_file_metadata_modified(metadata_block, block_index);
        state.mark_dirty();

        let signature = state
            .serialize(repository.clone(), &write_token)
            .await
            .expect("Failed to serialize");

        let tree = State::deserialize(repository.clone(), signature)
            .await
            .expect("Failed to deserialize state")
            .tree(repository.clone())
            .await
            .expect("Failed to load the tree");

        Seed {
            node_block: block_address(&repository, tree.hash_node, block_index).await,
            metadata_block: block_address(&repository, tree.hash_file_metadata, block_index).await,
            metadata_list: Address::zero_context_hash(tree.hash_file_metadata),
            node_list: Address::zero_context_hash(tree.hash_node),
            _tempdir: tempdir,
            store,
            repository,
            signature,
            block_index,
        }
    }

    /// Payload reads per address, taken while [`BURST`] tasks all ask one freshly
    /// deserialized state for the same block.
    ///
    /// The tree is loaded before counting starts, because it has a check-then-read
    /// of its own that the burst would otherwise measure instead.
    ///
    /// Blocks are held until the counts are taken, as a walk holds one it is
    /// descending through. A file metadata block is published only as a `Weak`, so
    /// a burst that dropped each block on arrival would read it again for the next
    /// task whatever the gate does.
    async fn reads_during_burst<F, Fut, T>(
        seed: &Seed,
        execution: &Arc<ExecutionContext>,
        read: F,
    ) -> BTreeMap<Address, u32>
    where
        F: Fn(Arc<State>, Arc<RepositoryContext>) -> Fut + Copy + Send + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let state = State::deserialize(seed.repository.clone(), seed.signature)
            .await
            .expect("Failed to deserialize state");
        state
            .tree(seed.repository.clone())
            .await
            .expect("Failed to load the tree");

        seed.store.take_reads();

        let mut tasks = Vec::with_capacity(BURST);
        for _ in 0..BURST {
            let state = state.clone();
            let repository = seed.repository.clone();
            #[allow(clippy::disallowed_methods)]
            tasks.push(
                runtime().spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                    read(state, repository).await
                })),
            );
        }
        let mut held = Vec::with_capacity(BURST);
        for task in tasks {
            held.push(task.await.expect("Block read task failed"));
        }

        let reads = seed.store.take_reads();
        drop(held);
        reads
    }

    /// Every walk descending through a block that is not resident wants it at the
    /// same time, and deserializing one is a store read and a decompress. The
    /// burst must cost the store one read of that block.
    #[tokio::test]
    async fn concurrent_readers_of_a_node_block_read_it_once() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let spawn_execution = execution.clone();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let block_index = seed.block_index;

                let reads = reads_during_burst(
                    &seed,
                    &spawn_execution,
                    move |state: Arc<State>, repository: Arc<RepositoryContext>| async move {
                        state
                            .block(repository, block_index)
                            .await
                            .expect("Failed to read the node block")
                    },
                )
                .await;

                assert_eq!(
                    reads.get(&seed.node_block).copied(),
                    Some(1),
                    "{BURST} readers of one node block must read it once"
                );
                assert!(
                    reads.values().all(|&count| count == 1),
                    "the burst must read nothing twice, got {reads:?}"
                );
                assert!(
                    !reads.contains_key(&seed.metadata_list)
                        && !reads.contains_key(&seed.metadata_block),
                    "a node block load reads no file metadata, got {reads:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The file metadata block is reached the same way and is far larger, and it
    /// draws on the same permits, so it owes the same guarantee.
    #[tokio::test]
    async fn concurrent_readers_of_a_file_metadata_block_read_it_once() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let spawn_execution = execution.clone();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let block_index = seed.block_index;

                let reads = reads_during_burst(
                    &seed,
                    &spawn_execution,
                    move |state: Arc<State>, repository: Arc<RepositoryContext>| async move {
                        state
                            .block_file_metadata(repository, block_index)
                            .await
                            .expect("Failed to read the file metadata block")
                    },
                )
                .await;

                assert_eq!(
                    reads.get(&seed.metadata_block).copied(),
                    Some(1),
                    "{BURST} readers of one file metadata block must read it once"
                );
                assert!(
                    reads.values().all(|&count| count == 1),
                    "the burst must read nothing twice, got {reads:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// Every add asks for its block's file metadata block, to clear what a recycled slot may
    /// still carry, and lets go of it when the slot is clear. A run of adds into one block must
    /// still cost the store one read of it.
    #[tokio::test]
    async fn adds_into_a_block_with_stored_metadata_read_it_once() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let state = State::deserialize(seed.repository.clone(), seed.signature)
                    .await
                    .expect("Failed to deserialize state");
                seed.store.take_reads();

                for index in 0..BURST {
                    let name = format!("added{index}");
                    let node = state
                        .node_add(
                            seed.repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&name),
                                ..Default::default()
                            },
                            &name,
                        )
                        .await
                        .expect("Failed to add a node");
                    assert_eq!(
                        NodeFileMetadataBlock::index(node_to_file_metadata(node)),
                        seed.block_index,
                        "every add lands in the block whose file metadata is stored"
                    );
                }

                let reads = seed.store.take_reads();
                assert_eq!(
                    reads.get(&seed.metadata_block).copied(),
                    Some(1),
                    "{BURST} adds into one block must read its file metadata block once"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// An add into a block with no file metadata stored is answered by the address list once
    /// it is read. Keeping the zeroed block the first such add is handed would hold 65,568 bytes
    /// for nothing.
    #[tokio::test]
    async fn a_state_keeps_no_metadata_block_with_nothing_stored() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let state = State::deserialize(seed.repository.clone(), seed.signature)
                    .await
                    .expect("Failed to deserialize state");

                let mut appended = None;
                for index in 0..=BLOCK_NODE_COUNT {
                    let name = format!("added{index}");
                    let node = state
                        .node_add(
                            seed.repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&name),
                                ..Default::default()
                            },
                            &name,
                        )
                        .await
                        .expect("Failed to add a node");
                    let block_index = NodeFileMetadataBlock::index(node_to_file_metadata(node));
                    if block_index != seed.block_index {
                        appended = Some(block_index);
                        break;
                    }
                }
                let block_index = appended.expect("The adds fill the seeded block");

                let kept = state
                    .try_block_file_metadata_existing(seed.repository.clone(), block_index)
                    .await
                    .expect("Failed to check the file metadata block");
                assert!(
                    kept.is_none(),
                    "a block with nothing stored stays out of memory"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The stored file metadata blocks a state checks are kept, but no more of them than the
    /// limit: past it, the block kept longest is let go of first. The tree holds a node carrying
    /// metadata in each of one block more than the limit.
    #[tokio::test]
    async fn a_state_keeps_the_metadata_blocks_it_checks_up_to_a_limit() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                let write_token = RepositoryWriteToken::acquire(path.as_path()).await;
                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(immutable_store, mutable_store)
                            .with_path(&path),
                    )
                    .with_write_token(write_token.share()),
                );

                let blocks = MAX_CHECKED_FILE_METADATA_BLOCKS + 1;
                let state = State::new();
                let mut stored = Vec::with_capacity(blocks);
                let mut index = 0;
                while stored.len() < blocks {
                    let name = format!("node{index}");
                    index += 1;
                    let node = state
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&name),
                                ..Default::default()
                            },
                            &name,
                        )
                        .await
                        .expect("Failed to add a node");
                    let metadata_node = node_to_file_metadata(node);
                    let block_index = NodeFileMetadataBlock::index(metadata_node);
                    if stored.last() == Some(&block_index) {
                        continue;
                    }
                    let metadata_block = state
                        .block_file_metadata(repository.clone(), block_index)
                        .await
                        .expect("Failed to read the file metadata block");
                    {
                        let mut writer = metadata_block.write();
                        writer.node(NodeFileMetadata::index(metadata_node)).metadata =
                            Hash::from_u64(9);
                        writer.mark_dirty();
                    }
                    state.block_file_metadata_modified(metadata_block, block_index);
                    stored.push(block_index);
                }
                state.mark_dirty();
                let signature = state
                    .serialize(repository.clone(), &write_token)
                    .await
                    .expect("Failed to serialize");

                let state = State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize state");
                let mut read = Vec::with_capacity(blocks);
                for &block_index in &stored {
                    let metadata_block = state
                        .try_block_file_metadata_existing(repository.clone(), block_index)
                        .await
                        .expect("Failed to read the file metadata block")
                        .expect("Every block has metadata stored");
                    read.push(Arc::downgrade(&metadata_block));
                }

                assert!(
                    read[0].upgrade().is_none(),
                    "the block read first is let go of once {blocks} have been read"
                );
                assert!(
                    read[1..].iter().all(|block| block.upgrade().is_some()),
                    "the {MAX_CHECKED_FILE_METADATA_BLOCKS} blocks read last stay in memory"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A block added since the file metadata address list was read stores nothing, which the
    /// list read already answers: adds spilling into two new blocks, and lookups of those
    /// blocks, read the list once and find nothing to clear in them. The seeded block is held
    /// throughout, so the adds into it read nothing.
    #[tokio::test]
    async fn new_blocks_read_the_file_metadata_address_list_once() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let state = State::deserialize(seed.repository.clone(), seed.signature)
                    .await
                    .expect("Failed to deserialize state");
                seed.store.take_reads();
                let _seeded = state
                    .block_file_metadata(seed.repository.clone(), seed.block_index)
                    .await
                    .expect("Failed to read the file metadata block");

                let mut added = Vec::with_capacity(2);
                let mut index = 0;
                while added.len() < 2 {
                    let name = format!("added{index}");
                    index += 1;
                    let node = state
                        .node_add(
                            seed.repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&name),
                                ..Default::default()
                            },
                            &name,
                        )
                        .await
                        .expect("Failed to add a node");
                    let block_index = NodeFileMetadataBlock::index(node_to_file_metadata(node));
                    if block_index != seed.block_index && added.last() != Some(&block_index) {
                        added.push(block_index);
                    }
                }

                for &block_index in &added {
                    let existing = state
                        .try_block_file_metadata_existing(seed.repository.clone(), block_index)
                        .await
                        .expect("Failed to check the file metadata block");
                    assert!(existing.is_none(), "block {block_index} stores nothing");
                    state
                        .block_file_metadata(seed.repository.clone(), block_index)
                        .await
                        .expect("Failed to read the file metadata block");
                }

                let reads = seed.store.take_reads();
                assert_eq!(
                    reads.get(&seed.metadata_list).copied(),
                    Some(1),
                    "the address list is read once, got {reads:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// Every future awaiting a lookup holds the lookup's future, whether or not the lookup loads,
    /// so the load stays in a box of its own.
    #[tokio::test]
    async fn block_lookups_keep_their_load_out_of_their_future() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (immutable_store, mutable_store, _execution) =
                    test_store_create().await.expect("Failed to create stores");
                let repository = Arc::new(RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ));
                let state = State::new();

                let node_block = state.block(repository.clone(), 0);
                let metadata_block = state.block_file_metadata(repository, 0);

                assert!(
                    size_of_val(&node_block) <= LOOKUP_FUTURE_BUDGET,
                    "a node block lookup holds {} bytes",
                    size_of_val(&node_block)
                );
                assert!(
                    size_of_val(&metadata_block) <= LOOKUP_FUTURE_BUDGET,
                    "a file metadata block lookup holds {} bytes",
                    size_of_val(&metadata_block)
                );
            })
            .await;
    }

    /// Futures awaiting a tree, a state or the deprecated name table hold the lookup's or the
    /// load's future, so the store read each may make stays in a box of its own.
    #[tokio::test]
    async fn tree_state_and_name_table_loads_keep_their_read_out_of_their_future() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (immutable_store, mutable_store, _execution) =
                    test_store_create().await.expect("Failed to create stores");
                let repository = Arc::new(RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ));
                let state = State::new();
                let options = immutable::read_options_from_repository(&repository);

                let tree = state.tree(repository.clone());
                let tree_read =
                    Tree::read_from_immutable(repository.clone(), Address::default(), options);
                let state_load = State::deserialize(repository.clone(), Hash::default());
                let state_read =
                    StateData::read_from_immutable(repository.clone(), Address::default(), options);
                let name_table = state.nametable(repository.clone());
                let name_table_read = NameTable::deserialize(repository, Hash::default());

                assert!(
                    size_of_val(&tree) < size_of_val(&tree_read),
                    "a tree lookup holds {} bytes, its read {}",
                    size_of_val(&tree),
                    size_of_val(&tree_read)
                );
                assert!(
                    size_of_val(&state_load) < size_of_val(&state_read),
                    "a state load holds {} bytes, its read {}",
                    size_of_val(&state_load),
                    size_of_val(&state_read)
                );
                assert!(
                    size_of_val(&name_table) < size_of_val(&name_table_read),
                    "a name table lookup holds {} bytes, its read {}",
                    size_of_val(&name_table),
                    size_of_val(&name_table_read)
                );
            })
            .await;
    }

    /// A walk that attributes its entries holds the attribution load in a box of its own, so the
    /// future of each entry, which walks a link's subtree through `enumerate_children`, does not
    /// hold the delta block read.
    #[tokio::test]
    async fn an_attributed_walk_keeps_the_delta_read_out_of_its_future() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (immutable_store, mutable_store, _execution) =
                    test_store_create().await.expect("Failed to create stores");
                let repository = Arc::new(RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ));
                let state = State::new();
                let mut tree_walk = lore_revision::state::TreeWalk::default();

                let walk = lore_revision::state::enumerate_children(
                    state.clone(),
                    repository.clone(),
                    ROOT_NODE,
                    lore_revision::util::path::RelativePath::new(),
                    0,
                    0,
                    0,
                    &mut tree_walk,
                    true,
                );
                let delta_read = state.delta_block(repository);

                assert!(
                    size_of_val(&walk) < size_of_val(&delta_read),
                    "an attributed walk holds {} bytes, the delta block read {}",
                    size_of_val(&walk),
                    size_of_val(&delta_read)
                );
            })
            .await;
    }

    /// A node block read holds its read of the current format, and the fallback to the older
    /// formats, which holds a read as large and the first read's error, stays in a box of its own.
    #[tokio::test]
    async fn a_node_block_read_keeps_the_older_formats_out_of_its_future() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (immutable_store, mutable_store, _execution) =
                    test_store_create().await.expect("Failed to create stores");
                let repository = Arc::new(RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ));
                let state = State::new();

                let read = NodeBlock::deserialize(repository.clone(), &state, Address::default());
                let fallback = lore_revision::node::read_older_node_block(
                    repository,
                    Address::default(),
                    lore_revision::immutable::ImmutableError::internal("the current format's read"),
                );

                assert!(
                    size_of_val(&read) < size_of_val(&fallback),
                    "a node block read holds {} bytes, the older formats' fallback {}",
                    size_of_val(&read),
                    size_of_val(&fallback)
                );
            })
            .await;
    }

    /// An add into a recycled slot whose name the name table refuses fails before it clears the
    /// metadata the slot still carries; the next add that takes the slot clears it.
    #[tokio::test]
    async fn an_add_refusing_its_name_leaves_the_recycled_slots_metadata() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let repository = seed.repository.clone();
                let state = State::deserialize(repository.clone(), seed.signature)
                    .await
                    .expect("Failed to deserialize state");
                let first = state
                    .find_subnode(repository.clone(), ROOT_NODE, hash_string("first"))
                    .await
                    .expect("the seeded node");
                lore_revision::state::node_discard_fused(state.clone(), repository.clone(), first)
                    .await
                    .expect("Failed to discard the seeded node");
                let slot_metadata = || {
                    let state = state.clone();
                    let repository = repository.clone();
                    async move {
                        let metadata_node = node_to_file_metadata(first);
                        let block = state
                            .block_file_metadata(
                                repository,
                                NodeFileMetadataBlock::index(metadata_node),
                            )
                            .await
                            .expect("Failed to read the file metadata block");
                        block
                            .read()
                            .node(NodeFileMetadata::index(metadata_node))
                            .metadata
                    }
                };
                let add = |name: &'static str| {
                    state.node_add(
                        repository.clone(),
                        ROOT_NODE,
                        Node {
                            name_hash: hash_string(name),
                            ..Default::default()
                        },
                        name,
                    )
                };

                assert!(add("..").await.is_err(), "the name table refuses `..`");
                assert_eq!(
                    slot_metadata().await,
                    Hash::from_u64(9),
                    "the refused add cleared the recycled slot's metadata"
                );

                let added = add("second").await.expect("Failed to add a node");
                assert_eq!(added, first, "the add takes the recycled slot");
                assert!(
                    slot_metadata().await.is_zero(),
                    "the add that took the slot cleared its metadata"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// An add whose slot's file metadata block cannot be read fails before the node is
    /// published: the parent's chain keeps only the children it had.
    #[tokio::test]
    async fn an_add_that_cannot_clear_its_slots_metadata_publishes_nothing() {
        let (_, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let seed = Box::pin(seeded_repository(mutable_store)).await;
                let state = State::deserialize(seed.repository.clone(), seed.signature)
                    .await
                    .expect("Failed to deserialize state");
                seed.store
                    .clone()
                    .obliterate(seed.repository.id, seed.metadata_block, Arc::default())
                    .await
                    .expect("Failed to obliterate the file metadata block");

                let added = state
                    .node_add(
                        seed.repository.clone(),
                        ROOT_NODE,
                        Node {
                            name_hash: hash_string("second"),
                            ..Default::default()
                        },
                        "second",
                    )
                    .await;

                assert!(
                    added.is_err(),
                    "the add cannot clear the slot's file metadata"
                );
                let children = state
                    .node_children(seed.repository.clone(), ROOT_NODE)
                    .await
                    .expect("the root's children");
                assert_eq!(
                    children.len(),
                    1,
                    "the root holds only the node it held: {children:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }
}

mod new_file_stream {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::task::Poll;

    use futures::StreamExt;
    use futures::task::ArcWake;
    use lore_revision::state::new_file_contents;
    use tokio::sync::mpsc::channel;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    /// Records whether the waker of a poll was woken.
    #[derive(Default)]
    struct Woken(AtomicBool);

    impl ArcWake for Woken {
        fn wake_by_ref(woken: &Arc<Self>) {
            woken.0.store(true, Ordering::SeqCst);
        }
    }

    impl Woken {
        fn take(&self) -> bool {
            self.0.swap(false, Ordering::SeqCst)
        }
    }

    type Item = Option<Result<Address, StateError>>;

    /// How many lists [`send_lists`] sends.
    const LISTS: usize = 3;

    /// Polls `stream` once with a waker that sets `woken`.
    fn poll_next(
        stream: &mut (impl futures::Stream<Item = Result<Address, StateError>> + Unpin),
        woken: &Arc<Woken>,
    ) -> Poll<Item> {
        let waker = futures::task::waker(woken.clone());
        stream.poll_next_unpin(&mut std::task::Context::from_waker(&waker))
    }

    fn address(index: u64) -> Address {
        Address::zero_context_hash(Hash::hash_buffer(&index.to_le_bytes()))
    }

    fn failure() -> StateError {
        StateError::internal("a directory failed")
    }

    /// Polls `stream` until it ends, checking that it yields only addresses and is never pending.
    fn drain(
        stream: &mut (impl futures::Stream<Item = Result<Address, StateError>> + Unpin),
        woken: &Arc<Woken>,
    ) -> Vec<Address> {
        let mut yielded = Vec::new();
        loop {
            match poll_next(stream, woken) {
                Poll::Ready(Some(Ok(address))) => yielded.push(address),
                Poll::Ready(None) => return yielded,
                polled => panic!("the stream yields every address and ends: {polled:?}"),
            }
        }
    }

    /// Polls `stream` until it is pending, checking that it yields only addresses until then.
    fn take_until_pending(
        stream: &mut (impl futures::Stream<Item = Result<Address, StateError>> + Unpin),
        woken: &Arc<Woken>,
    ) -> Vec<Address> {
        let mut yielded = Vec::new();
        loop {
            match poll_next(stream, woken) {
                Poll::Ready(Some(Ok(address))) => yielded.push(address),
                Poll::Pending => return yielded,
                polled @ Poll::Ready(_) => {
                    panic!("the stream yields every address and is pending: {polled:?}")
                }
            }
        }
    }

    /// Sends three lists of addresses on `addresses`, and returns the addresses in the order sent.
    fn send_lists(addresses: &tokio::sync::mpsc::Sender<Vec<Address>>) -> Vec<Address> {
        let lists = [
            vec![address(0), address(1)],
            vec![address(2)],
            vec![address(3), address(4)],
        ];
        for list in &lists {
            addresses
                .try_send(list.clone())
                .expect("the stream receives");
        }
        lists.concat()
    }

    /// Every address list sent before the failures sender drops is yielded, in order, whether or
    /// not the stream was polled pending before the lists were sent. The stream is then pending
    /// while the addresses sender lives, yields the lists sent after, and ends once it drops.
    #[test]
    fn every_list_sent_is_yielded_when_the_failures_sender_drops_first() {
        for polled_first in [false, true] {
            let (addresses, sent) = channel(LISTS);
            let (failures, failed) = unbounded_channel::<StateError>();
            let mut stream = new_file_contents(sent, failed);
            let woken = Arc::new(Woken::default());
            if polled_first {
                assert!(poll_next(&mut stream, &woken).is_pending());
            }
            let expected = send_lists(&addresses);
            assert_eq!(
                woken.take(),
                polled_first,
                "the lists wake a pending stream"
            );
            drop(failures);
            assert_eq!(
                take_until_pending(&mut stream, &woken),
                expected,
                "polled first: {polled_first}"
            );
            woken.take();
            let expected = send_lists(&addresses);
            assert!(woken.take(), "the lists wake the stream");
            drop(addresses);
            assert_eq!(
                drain(&mut stream, &woken),
                expected,
                "polled first: {polled_first}"
            );
        }
    }

    /// A failure is yielded ahead of the addresses sent before it that the stream has not yielded,
    /// whether the stream has yielded none of them or the first of a list.
    #[test]
    fn a_failure_is_yielded_ahead_of_the_lists_sent_before_it() {
        for taken in [0, 1] {
            let (addresses, sent) = channel(LISTS);
            let (failures, failed) = unbounded_channel();
            let mut stream = new_file_contents(sent, failed);
            let woken = Arc::new(Woken::default());
            let expected = send_lists(&addresses);
            for address in &expected[..taken] {
                assert!(
                    matches!(poll_next(&mut stream, &woken), Poll::Ready(Some(Ok(yielded))) if yielded == *address)
                );
            }
            failures.send(failure()).expect("the stream receives");
            match poll_next(&mut stream, &woken) {
                Poll::Ready(Some(Err(err))) => assert!(err.is_internal(), "{err:?}"),
                polled => panic!("the failure is yielded first, {taken} taken: {polled:?}"),
            }
        }
    }

    /// Every address list sent before the addresses sender drops is yielded, in order, whether or
    /// not the stream was polled pending before the lists were sent. The stream is then pending
    /// while the failures sender lives, is woken by the failure sent next, which it yields, and
    /// ends once the failures sender drops.
    #[test]
    fn the_stream_ends_only_once_both_senders_are_dropped() {
        for polled_first in [false, true] {
            let (addresses, sent) = channel(LISTS);
            let (failures, failed) = unbounded_channel();
            let mut stream = new_file_contents(sent, failed);
            let woken = Arc::new(Woken::default());
            if polled_first {
                assert!(poll_next(&mut stream, &woken).is_pending());
            }
            let expected = send_lists(&addresses);
            assert_eq!(
                woken.take(),
                polled_first,
                "the lists wake a pending stream"
            );
            drop(addresses);
            assert_eq!(
                take_until_pending(&mut stream, &woken),
                expected,
                "polled first: {polled_first}"
            );
            failures.send(failure()).expect("the stream receives");
            assert!(woken.take(), "the failure wakes the stream");
            match poll_next(&mut stream, &woken) {
                Poll::Ready(Some(Err(err))) => assert!(err.is_internal(), "{err:?}"),
                polled => panic!("the failure is yielded: {polled:?}"),
            }
            assert!(poll_next(&mut stream, &woken).is_pending());
            drop(failures);
            assert!(woken.take(), "the closing wakes the stream");
            assert!(matches!(poll_next(&mut stream, &woken), Poll::Ready(None)));
        }
    }
}

mod collect_fragment_lists {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use lore_base::types::Fragment;
    use lore_base::types::TypedBytes;
    use lore_revision::runtime::Cancellation;
    use lore_revision::state::COLLECT_LISTS;
    use lore_revision::state::COLLECT_LOOKUPS;
    use lore_revision::state::COLLECT_QUERIES;
    use lore_revision::state::CollectEntry;
    use lore_revision::state::CollectFrame;
    use lore_revision::state::DESCRIBE_BATCH;
    use lore_revision::state::ListsSeen;
    use lore_revision::state::NEW_FILE_BATCH;
    use lore_revision::state::NEW_FILE_FEED;
    use lore_revision::state::NEW_FILE_WALKERS;
    use lore_revision::state::NamedBy;
    use lore_revision::state::NewFileContents;
    use lore_revision::state::NewFileDirectories;
    use lore_revision::state::collect_new_content_fragments;
    use lore_revision::state::collect_new_file_addresses;
    use lore_revision::state::collect_new_file_fragments;
    use lore_revision::state::collect_streamed_addresses;
    use lore_revision::state::next_list_entry;
    use lore_revision::store::composite::CompositeStoreBuilder;
    use lore_storage::FragmentReference;
    use lore_storage::defragment::MAX_FRAGMENT_TREE_DEPTH;
    use lore_storage::errors::Disconnected;
    use lore_storage::fragment_flags::FragmentFlags;
    use lore_storage::test_util::CallGate;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;

    use super::*;

    const LEAF_SIZE: u64 = 100;

    /// A repository whose store keeps each payload read, description and query of an address,
    /// refuses a query of more than `max_query_batch` addresses, fails the call `refused` holds on
    /// its address, and cancels the cancellation `cancelling` holds at the call it names.
    struct Fixture {
        repository: Arc<RepositoryContext>,
        /// The repository the collections read through: `repository`, unless the test reads
        /// through another store.
        collecting: Arc<RepositoryContext>,
        calls: Arc<Mutex<Vec<(ImmutableCall, Address)>>>,
        refused: Arc<Mutex<Option<(ImmutableCall, Address)>>>,
        /// How many calls the store has failed as `refused` holds.
        refusals: Arc<std::sync::atomic::AtomicUsize>,
        cancelling: Arc<Mutex<Option<(ImmutableCall, Address, Cancellation)>>>,
        /// The address the store describes as a fragment list, whatever it holds there.
        listed: Arc<Mutex<Option<Address>>>,
        test_repository: crate::helper::TestRepository,
    }

    impl Fixture {
        async fn new(
            immutable_store: Arc<dyn lore_storage::ImmutableStore>,
            mutable_store: Arc<dyn lore_storage::MutableStore>,
            max_query_batch: Option<usize>,
            gate: Option<Arc<CallGate>>,
        ) -> Self {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let refused: Arc<Mutex<Option<(ImmutableCall, Address)>>> = Arc::default();
            let cancelling: Arc<Mutex<Option<(ImmutableCall, Address, Cancellation)>>> =
                Arc::default();
            let listed: Arc<Mutex<Option<Address>>> = Arc::default();
            let (kept, refusing, cancel) = (calls.clone(), refused.clone(), cancelling.clone());
            let refusals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let refusing_count = refusals.clone();
            let listing = listed.clone();
            let store = HookedImmutableStore::wrap_describing(
                immutable_store,
                max_query_batch,
                gate,
                move |call, _, address| {
                    if *refusing.lock().unwrap() == Some((call, address)) {
                        refusing_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return Err(lore_storage::StoreError::from(Disconnected));
                    }
                    if let Some((at, on, cancellation)) = &*cancel.lock().unwrap()
                        && (*at, *on) == (call, address)
                    {
                        cancellation.cancel();
                    }
                    if matches!(
                        call,
                        ImmutableCall::Get | ImmutableCall::GetMetadata | ImmutableCall::Query
                    ) {
                        kept.lock().unwrap().push((call, address));
                    }
                    Ok(())
                },
                move |address, described| {
                    if *listing.lock().unwrap() == Some(address) {
                        described.fragment.flags |= FragmentFlags::PayloadFragmented.bits();
                    }
                },
            );
            let fixture = test_repository_create(
                store,
                mutable_store,
                RepositoryId::from(uuid::Uuid::now_v7()),
            )
            .await;
            Self {
                repository: fixture.repository.clone(),
                collecting: fixture.repository.clone(),
                calls,
                refused,
                refusals,
                cancelling,
                listed,
                test_repository: fixture,
            }
        }

        async fn put(&self, address: Address, fragment: Fragment, payload: Vec<u8>) {
            self.repository
                .immutable_store()
                .put(
                    self.repository.id,
                    address,
                    fragment,
                    Some(Bytes::from(payload)),
                    false,
                )
                .await
                .expect("Failed to store a fragment");
        }

        /// Stores the fragment at `address` through `collecting`, as a write the durable store of
        /// a composite takes, so that the store the collections read answers it as durable.
        async fn put_durably(&self, address: Address, fragment: Fragment, payload: Vec<u8>) {
            self.collecting
                .immutable_store()
                .put(
                    self.collecting.id,
                    address,
                    fragment,
                    Some(Bytes::from(payload)),
                    false,
                )
                .await
                .expect("Failed to store a fragment durably");
        }

        /// A stored leaf of [`LEAF_SIZE`] bytes that `seed` makes distinct.
        async fn leaf(&self, seed: u64) -> Hash {
            let (address, fragment, payload) = leaf_fragment(seed);
            self.put(address, fragment, payload).await;
            address.hash
        }

        /// [`Self::leaf`], stored durably ([`Self::put_durably`]).
        async fn durable_leaf(&self, seed: u64) -> Hash {
            let (address, fragment, payload) = leaf_fragment(seed);
            self.put_durably(address, fragment, payload).await;
            address.hash
        }

        /// Durable leaves ([`Self::durable_leaf`]) of the seeds from `first`, `count` of them.
        async fn durable_leaves(&self, first: u64, count: usize) -> Vec<Hash> {
            let mut leaves = Vec::with_capacity(count);
            for seed in first..first + count as u64 {
                leaves.push(self.durable_leaf(seed).await);
            }
            leaves
        }

        /// A stored fragment list of `entries`, each a hash and its offset, declaring
        /// `size_content` bytes.
        async fn list(&self, entries: &[(Hash, u64)], size_content: u64) -> Address {
            let (address, fragment, payload) = list_fragment(entries, size_content);
            self.put(address, fragment, payload).await;
            address
        }

        /// [`Self::list`], stored durably ([`Self::put_durably`]).
        async fn durable_list(&self, entries: &[(Hash, u64)], size_content: u64) -> Address {
            let (address, fragment, payload) = list_fragment(entries, size_content);
            self.put_durably(address, fragment, payload).await;
            address
        }

        /// A durable list ([`Self::durable_list`]) of `leaves`, each [`LEAF_SIZE`] bytes from
        /// `offset`.
        async fn durable_list_of(&self, leaves: &[Hash], offset: u64) -> Address {
            let (entries, size_content) = leaf_entries(leaves, offset);
            self.durable_list(&entries, size_content).await
        }

        /// A list ([`Self::list`]) of `leaves`, each [`LEAF_SIZE`] bytes from the start, stored
        /// but not durably.
        async fn list_of(&self, leaves: &[Hash]) -> Address {
            let (entries, size_content) = leaf_entries(leaves, 0);
            self.list(&entries, size_content).await
        }

        /// A list of two stored leaves from `offset`, which `seed` makes distinct.
        async fn leaf_list(&self, seed: u64, offset: u64) -> Address {
            let first = self.leaf(seed).await;
            let second = self.leaf(seed + 1).await;
            self.list(
                &[(first, offset), (second, offset + LEAF_SIZE)],
                2 * LEAF_SIZE,
            )
            .await
        }

        /// The fragments a push of a revision holding a file of each of `contents` collects
        /// against an empty revision.
        async fn collect(&self, contents: &[Address]) -> Result<Vec<Address>, StateError> {
            self.collect_as(contents, Collection::New).await
        }

        /// The fragments `collection` keeps of a revision holding a file of each of `contents`,
        /// against an empty revision.
        async fn collect_as(
            &self,
            contents: &[Address],
            collection: Collection,
        ) -> Result<Vec<Address>, StateError> {
            self.collect_with_metadata(contents, None, collection).await
        }

        /// [`Self::collect_as`], the first file given the file metadata blob `metadata`, where set.
        async fn collect_with_metadata(
            &self,
            contents: &[Address],
            metadata: Option<Hash>,
            collection: Collection,
        ) -> Result<Vec<Address>, StateError> {
            let state_to = self
                .revision_holding(&self.repository, contents, metadata)
                .await;
            self.collect_revision(state_to, collection).await
        }

        /// [`Self::collect_with_metadata`] of a revision stored durably through `collecting`,
        /// so that the collection keeps none of the fragments of its tree.
        async fn collect_durable_revision(
            &self,
            contents: &[Address],
            metadata: Option<Hash>,
            collection: Collection,
        ) -> Result<Vec<Address>, StateError> {
            let state_to = self
                .revision_holding(&self.collecting, contents, metadata)
                .await;
            self.collect_revision(state_to, collection).await
        }

        /// A revision stored in `repository` holding a file of each of `contents`, the first file
        /// given the file metadata blob `metadata`, where set.
        async fn revision_holding(
            &self,
            repository: &Arc<RepositoryContext>,
            contents: &[Address],
            metadata: Option<Hash>,
        ) -> Arc<State> {
            let state_to = State::new();
            for (index, content) in contents.iter().enumerate() {
                let name = format!("file-{index}");
                let node = state_to
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        file_node(&name, *content),
                        &name,
                    )
                    .await
                    .expect("Failed to add a file");
                if index == 0
                    && let Some(metadata) = metadata
                {
                    set_file_metadata(&state_to, repository, node, metadata).await;
                }
            }
            let signature = state_to
                .serialize(repository.clone(), &self.test_repository.write_token)
                .await
                .expect("Failed to serialize the state");
            State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize the state")
        }

        /// The fragments `collection` keeps of `state_to` against an empty revision.
        async fn collect_revision(
            &self,
            state_to: Arc<State>,
            collection: Collection,
        ) -> Result<Vec<Address>, StateError> {
            self.calls.lock().unwrap().clear();
            collect_fragments(
                self.collecting.clone(),
                State::new(),
                state_to,
                collection,
                Arc::new(StoreRequestTracker::default()),
            )
            .await
        }

        /// The addresses one walk of `contents` alone keeps for `collection`, through
        /// `collecting`, sorted: an address once for each reference the walk follows to it.
        async fn walk(&self, contents: &[Address], collection: Collection) -> Vec<Address> {
            let walked = collect_streamed_addresses(
                self.collecting.clone(),
                futures::stream::iter(contents.iter().copied().map(Ok)),
                collection,
                Arc::new(StoreRequestTracker::default()),
                &ListsSeen::default(),
            )
            .await
            .unwrap_or_else(|err| panic!("{collection:?} walks the contents: {err:?}"));
            sorted(walked)
        }

        /// How many times the store was asked `call` of `address` since the last collection
        /// started.
        fn calls_of(&self, call: ImmutableCall, address: Address) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|made| **made == (call, address))
                .count()
        }

        fn loads_of(&self, address: Address) -> usize {
            self.calls_of(ImmutableCall::Get, address)
        }
    }

    /// A leaf of [`LEAF_SIZE`] bytes that `seed` makes distinct: its address, its fragment and its
    /// payload.
    fn leaf_fragment(seed: u64) -> (Address, Fragment, Vec<u8>) {
        let mut payload = vec![0u8; LEAF_SIZE as usize];
        payload[..8].copy_from_slice(&seed.to_le_bytes());
        let address = Address::zero_context_hash(lore_storage::hash_slice(&payload));
        let fragment = Fragment {
            flags: 0,
            size_payload: LEAF_SIZE as u32,
            size_content: LEAF_SIZE,
        };
        (address, fragment, payload)
    }

    /// A fragment list of `entries`, each a hash and its offset, declaring `size_content` bytes:
    /// its address, its fragment and its payload.
    fn list_fragment(entries: &[(Hash, u64)], size_content: u64) -> (Address, Fragment, Vec<u8>) {
        let references: Vec<FragmentReference> = entries
            .iter()
            .map(|&(hash, offset_content)| FragmentReference {
                hash,
                offset_content,
            })
            .collect();
        let payload = references.as_bytes().to_vec();
        let address = Address::zero_context_hash(lore_storage::hash_slice(&payload));
        let fragment = Fragment {
            flags: FragmentFlags::PayloadFragmented.bits(),
            size_payload: payload.len() as u32,
            size_content,
        };
        (address, fragment, payload)
    }

    /// The entries of a list of `leaves`, each [`LEAF_SIZE`] bytes from `offset`, and the bytes
    /// they cover.
    fn leaf_entries(leaves: &[Hash], offset: u64) -> (Vec<(Hash, u64)>, u64) {
        let entries = leaves
            .iter()
            .zip((offset..).step_by(LEAF_SIZE as usize))
            .map(|(&hash, offset)| (hash, offset))
            .collect();
        (entries, leaves.len() as u64 * LEAF_SIZE)
    }

    /// The hash of a leaf no store holds, which `seed` makes distinct.
    fn absent_leaf(seed: u64) -> Hash {
        lore_storage::hash_slice(format!("absent leaf {seed}").as_bytes())
    }

    /// `addresses` sorted, as a walk's result is compared.
    fn sorted(mut addresses: Vec<Address>) -> Vec<Address> {
        addresses.sort_unstable();
        addresses
    }

    /// The addresses of `hashes`, under the zero context.
    fn addresses_of(hashes: &[Hash]) -> Vec<Address> {
        hashes
            .iter()
            .map(|&hash| Address::zero_context_hash(hash))
            .collect()
    }

    /// Runs `test` on a new [`Fixture`] under an execution context, its store answering queries
    /// of at most `max_query_batch` addresses.
    async fn with_fixture<F, Fut>(max_query_batch: Option<usize>, test: F)
    where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        with_gated_fixture(max_query_batch, None, test).await;
    }

    /// Sets the file metadata blob of `node` in `state` to `metadata`, as a metadata set does.
    async fn set_file_metadata(
        state: &State,
        repository: &Arc<RepositoryContext>,
        node: NodeID,
        metadata: Hash,
    ) {
        let (index, slot) = (
            node as usize / BLOCK_NODE_COUNT,
            node as usize % BLOCK_NODE_COUNT,
        );
        let block = state
            .block_file_metadata(repository.clone(), index)
            .await
            .expect("Failed to load a file metadata block");
        let dirtied = {
            let mut writer = block.write();
            writer.node(slot).metadata = metadata;
            writer.mark_dirty()
        };
        if dirtied {
            state.block_file_metadata_modified(block, index);
        }
        state.mark_dirty();
    }

    /// The address of a stored file metadata blob whose one value is the address `value`.
    async fn metadata_naming(repository: &Arc<RepositoryContext>, value: Address) -> Hash {
        let mut metadata = Metadata::new();
        metadata
            .set_address("value", value)
            .expect("Failed to set a metadata value");
        metadata
            .serialize(repository.clone())
            .await
            .expect("Failed to store the metadata")
    }

    /// Runs `collect` while `gate` holds its calls, and checks that the gate holds `limit` calls
    /// and no more before it opens.
    async fn collect_gated<T>(
        gate: &CallGate,
        limit: usize,
        collect: impl Future<Output = T>,
    ) -> T {
        let (collected, ()) = tokio::join!(collect, async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while gate.held() < limit {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the gate holds as many calls as the limit");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert_eq!(gate.held(), limit);
            gate.open();
        });
        collected
    }

    /// [`with_fixture`], its store holding the calls `gate`, where set, takes until it opens.
    async fn with_gated_fixture<F, Fut>(
        max_query_batch: Option<usize>,
        gate: Option<Arc<CallGate>>,
        test: F,
    ) where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                test(Fixture::new(immutable_store, mutable_store, max_query_batch, gate).await)
                    .await;
            }))
            .await
            .expect("Test task failed");
    }

    /// A walk of more contents than it describes at once holds [`COLLECT_LOOKUPS`] descriptions
    /// in flight, and collects each content.
    #[tokio::test]
    async fn a_walk_holds_its_limit_of_descriptions_in_flight() {
        let leaves: Arc<Mutex<HashSet<Hash>>> = Arc::default();
        let held = leaves.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::GetMetadata && held.lock().unwrap().contains(&address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let mut contents = Vec::new();
            for seed in 0..(COLLECT_LOOKUPS as u64 + 100) {
                contents.push(Address::zero_context_hash(fixture.leaf(seed).await));
            }
            leaves
                .lock()
                .unwrap()
                .extend(contents.iter().map(|address| address.hash));
            let collected = collect_gated(&gate, COLLECT_LOOKUPS, fixture.collect(&contents))
                .await
                .expect("every content is collected");
            for content in &contents {
                assert!(collected.contains(content));
            }
        })
        .await;
    }

    /// A walk of more fragment lists than it holds loads [`COLLECT_LISTS`] at once, and collects
    /// the leaves of each.
    #[tokio::test]
    async fn a_walk_holds_its_limit_of_lists() {
        let lists: Arc<Mutex<HashSet<Hash>>> = Arc::default();
        let held = lists.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && held.lock().unwrap().contains(&address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let mut contents = Vec::new();
            for seed in 0..(4 * COLLECT_LISTS as u64) {
                contents.push(fixture.leaf_list(2 * seed, 0).await);
            }
            lists
                .lock()
                .unwrap()
                .extend(contents.iter().map(|address| address.hash));
            let collected = collect_gated(&gate, COLLECT_LISTS, fixture.collect(&contents))
                .await
                .expect("every list is collected");
            for seed in 0..(8 * COLLECT_LISTS as u64) {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// A list of more leaves than the queries a walk keeps in flight ask for holds
    /// [`COLLECT_QUERIES`] queries in flight, and collects each leaf.
    #[tokio::test]
    async fn a_walk_holds_its_limit_of_queries_in_flight() {
        const LIMIT: usize = 4;
        let leaves: Arc<Mutex<HashSet<Hash>>> = Arc::default();
        let held = leaves.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Query && held.lock().unwrap().contains(&address.hash)
        });
        with_gated_fixture(Some(LIMIT), Some(gate.clone()), |fixture| async move {
            let mut entries = Vec::new();
            for seed in 0..((COLLECT_QUERIES + 10) * LIMIT) as u64 {
                entries.push((fixture.leaf(seed).await, seed * LEAF_SIZE));
            }
            let list = fixture
                .list(&entries, entries.len() as u64 * LEAF_SIZE)
                .await;
            leaves
                .lock()
                .unwrap()
                .extend(entries.iter().map(|&(hash, _)| hash));
            let collected = collect_gated(&gate, COLLECT_QUERIES, fixture.collect(&[list]))
                .await
                .expect("every leaf is collected");
            for &(hash, _) in &entries {
                assert!(collected.contains(&Address::zero_context_hash(hash)));
            }
        })
        .await;
    }

    /// A stored list of `sublists` lists of two lists of two leaves, each list distinct, with the
    /// lists it names and the lists they name. Where `holes`, the second list of each holds only a
    /// hole.
    async fn wide_list_of_lists(
        fixture: &Fixture,
        sublists: u64,
        holes: bool,
    ) -> (Address, Vec<Address>, Vec<Address>) {
        let (first, second) = (fixture.leaf(1).await, fixture.leaf(2).await);
        let (mut named, mut below) = (Vec::new(), Vec::new());
        for index in 0..sublists {
            let offset = index * 4 * LEAF_SIZE;
            let mut halves = Vec::new();
            for half in [0, 2 * LEAF_SIZE] {
                let at = offset + half;
                let entries = if holes && half != 0 {
                    vec![(Hash::default(), at)]
                } else {
                    vec![(first, at), (second, at + LEAF_SIZE)]
                };
                let list = fixture.list(&entries, 2 * LEAF_SIZE).await;
                halves.push((list.hash, at));
                below.push(list);
            }
            named.push(fixture.list(&halves, 4 * LEAF_SIZE).await);
        }
        let entries: Vec<(Hash, u64)> = named
            .iter()
            .enumerate()
            .map(|(index, list)| (list.hash, index as u64 * 4 * LEAF_SIZE))
            .collect();
        let top = fixture.list(&entries, sublists * 4 * LEAF_SIZE).await;
        (top, named, below)
    }

    /// A list naming more lists than a walk holds waiting describes no more of its entries while
    /// [`COLLECT_LOOKUPS`] lists wait, however many it names: with the loads of the lists it names
    /// held, fewer than twice [`COLLECT_LOOKUPS`] of them, beside those loading, are described.
    /// Each list it names, of a list of leaves and a list holding only a hole, is walked: a list
    /// of leaves that leaves the walk with no leaf to ask for frees its place for the lists waiting.
    /// The watcher pauses 10 ms once the loads are held and the lists wait, before it counts the
    /// lists described, so that a walk that describes past its bound has time to show it.
    #[tokio::test]
    async fn a_list_of_more_lists_than_a_walk_holds_waiting_is_described_as_they_load() {
        let lists: Arc<Mutex<HashSet<Hash>>> = Arc::default();
        let held = lists.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && held.lock().unwrap().contains(&address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let (top, named, below) =
                wide_list_of_lists(&fixture, 3 * COLLECT_LOOKUPS as u64, true).await;
            lists
                .lock()
                .unwrap()
                .extend(named.iter().map(|address| address.hash));
            let described = || {
                named
                    .iter()
                    .map(|&list| fixture.calls_of(ImmutableCall::GetMetadata, list))
                    .sum::<usize>()
            };
            let watched = async {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while gate.held() < COLLECT_LISTS - 1 || described() < COLLECT_LOOKUPS {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the gate holds the loads of the lists named, with lists waiting");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                let described = described();
                gate.open();
                described
            };
            let contents = [top];
            let (collected, described) = tokio::join!(fixture.collect(&contents), watched);
            let collected = collected.expect("the list is collected");
            assert!(
                described < 2 * COLLECT_LOOKUPS + COLLECT_LISTS,
                "{described} lists described"
            );
            for list in below {
                assert!(collected.contains(&list), "every list named is walked");
            }
        })
        .await;
    }

    /// A walk whose every place holds a list of fragment lists with entries left, while
    /// [`COLLECT_LOOKUPS`] lists wait, goes on past its bounds and collects every list, for each
    /// collection, whether the lists below hold leaves or only a hole.
    #[tokio::test]
    async fn a_walk_whose_places_all_hold_lists_of_lists_collects_every_list() {
        with_fixture(None, |fixture| async move {
            for holes in [false, true] {
                let (top, named, below) =
                    wide_list_of_lists(&fixture, 3 * COLLECT_LOOKUPS as u64, holes).await;
                for collection in [Collection::New, Collection::All] {
                    let collected = tokio::time::timeout(
                        std::time::Duration::from_secs(120),
                        fixture.collect_as(&[top], collection),
                    )
                    .await
                    .expect("the walk ends")
                    .expect("the list is collected");
                    for list in named.iter().chain(&below) {
                        assert!(collected.contains(list), "{collection:?}, holes {holes}");
                    }
                }
            }
        })
        .await;
    }

    /// Lists of one entry the store lacks, more than a walk holds waiting, are each collected with
    /// their entry: a list whose one entry the walk takes as it loads the list holds no place among
    /// the lists the walk holds, so the walk does not end with lists left to load.
    #[tokio::test]
    async fn lists_of_one_absent_entry_past_the_walk_bounds_are_each_collected() {
        with_fixture(None, |fixture| async move {
            let (mut contents, mut absent) = (Vec::new(), Vec::new());
            for seed in 0..3 * COLLECT_LOOKUPS as u64 {
                let entry = lore_storage::hash_slice(&seed.to_le_bytes());
                absent.push(Address::zero_context_hash(entry));
                contents.push(fixture.list(&[(entry, 0)], LEAF_SIZE).await);
            }
            let collected = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                fixture.collect(&contents),
            )
            .await
            .expect("the walk ends")
            .expect("the lists are collected");
            for entry in absent {
                assert!(collected.contains(&entry), "the absent entry is collected");
            }
        })
        .await;
    }

    /// A list of fragment lists leaves the walk's frames as its last entry is taken, so that a
    /// list whose entries are all taken holds no place among the lists the walk holds.
    #[test]
    fn a_list_leaves_the_walk_as_its_last_entry_is_taken() {
        let references = [0u8, 1].map(|seed| FragmentReference {
            hash: Hash::from([seed; 32]),
            offset_content: u64::from(seed) * LEAF_SIZE,
        });
        let mut frames = vec![CollectFrame {
            list: Bytes::from(references.as_bytes().to_vec()).to_aligned::<FragmentReference>(),
            context: Context::default(),
            depth: 1,
            next: 0,
            level_end: 2 * LEAF_SIZE,
            among_lists: true,
        }];
        for reference in &references {
            let start = reference.offset_content;
            let entry = next_list_entry(&mut frames).expect("the list is checked");
            assert_eq!(
                entry,
                Some(CollectEntry {
                    address: Address::zero_context_hash(reference.hash),
                    depth: 1,
                    named_by: NamedBy::ListOfLists(start..start + LEAF_SIZE),
                })
            );
        }
        assert!(frames.is_empty());
        assert_eq!(next_list_entry(&mut frames).expect("no list is held"), None);
    }

    /// A description the store fails leaves the descriptions of its batch to finish before the
    /// collection fails with it, rather than dropping them part way.
    #[tokio::test]
    async fn a_failed_description_awaits_the_others_of_its_batch() {
        let held: Arc<Mutex<Option<Hash>>> = Arc::default();
        let holding = held.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::GetMetadata && *holding.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let mut contents = [
                Address::zero_context_hash(fixture.leaf(1).await),
                Address::zero_context_hash(fixture.leaf(2).await),
            ];
            contents.sort_unstable();
            *held.lock().unwrap() = Some(contents[0].hash);
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::GetMetadata, contents[1]));
            let opened = std::sync::atomic::AtomicBool::new(false);
            let (collected, ()) = tokio::join!(
                async {
                    let collected = fixture.collect(&contents).await;
                    assert!(
                        opened.load(std::sync::atomic::Ordering::SeqCst),
                        "the collection ends before the held description"
                    );
                    collected
                },
                async {
                    tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        while gate.held() == 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .expect("the gate holds the other description of the batch");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    opened.store(true, std::sync::atomic::Ordering::SeqCst);
                    gate.open();
                }
            );
            let err = collected.expect_err("the store fails a description");
            assert!(err.is_disconnected(), "{err:?}");
        })
        .await;
    }

    /// A fragment list a file's metadata names is walked, and its leaves collected.
    #[tokio::test]
    async fn the_leaves_of_a_list_file_metadata_names_are_collected() {
        with_fixture(None, |fixture| async move {
            let content = Address::zero_context_hash(fixture.leaf(0).await);
            let list = fixture.leaf_list(1, 0).await;
            let metadata = metadata_naming(&fixture.repository, list).await;
            let collected = fixture
                .collect_with_metadata(&[content], Some(metadata), Collection::New)
                .await
                .expect("the file and its metadata are collected");
            for seed in [1, 2] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// File metadata blobs, each naming a leaf of its own, for the collections of a node added in
    /// a slot whose earlier value no node used.
    struct SlotMetadata {
        /// Of the file kept in both revisions, unchanged.
        kept: Hash,
        /// Of the file changed between the revisions, in the earlier revision.
        changed_from: Hash,
        /// Of the file changed between the revisions, in the later revision.
        changed_to: Hash,
        /// Held by the slot of the added node in both revisions.
        added: Hash,
        /// Held in the later revision by a slot no node uses.
        unused: Hash,
        /// Every blob above and the leaf each names.
        candidates: HashSet<Address>,
    }

    impl SlotMetadata {
        async fn new(fixture: &Fixture) -> Self {
            let mut candidates = HashSet::new();
            let mut blobs = [Hash::default(); 5];
            for (seed, blob) in (10..).zip(blobs.iter_mut()) {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                *blob = metadata_naming(&fixture.repository, leaf).await;
                candidates.insert(leaf);
                candidates.insert(Address::zero_context_hash(*blob));
            }
            let [kept, changed_from, changed_to, added, unused] = blobs;
            Self {
                kept,
                changed_from,
                changed_to,
                added,
                unused,
                candidates,
            }
        }

        /// The addresses of the blobs `blobs` and the leaf each names.
        async fn naming(
            &self,
            repository: &Arc<RepositoryContext>,
            blobs: &[Hash],
        ) -> Vec<Address> {
            let mut addresses = Vec::with_capacity(2 * blobs.len());
            for &blob in blobs {
                let metadata = Metadata::deserialize(repository.clone(), blob)
                    .await
                    .expect("Failed to read a metadata blob");
                addresses.push(Address::zero_context_hash(blob));
                addresses.push(
                    metadata
                        .get_address("value")
                        .expect("Failed to read the metadata value"),
                );
            }
            sorted(addresses)
        }

        /// The addresses of `collected` among [`Self::candidates`], sorted.
        fn among(&self, collected: &[Address]) -> Vec<Address> {
            sorted(
                collected
                    .iter()
                    .filter(|address| self.candidates.contains(address))
                    .copied()
                    .collect(),
            )
        }
    }

    /// The slots of the earlier revision ([`earlier_with_an_unused_slot`]).
    struct EarlierSlots {
        changed: NodeID,
        added: NodeID,
    }

    /// A stored revision holding the files `kept` and `changed`, with the blobs
    /// [`SlotMetadata::kept`] and [`SlotMetadata::changed_from`], and the blob
    /// [`SlotMetadata::added`] in the slot of a discarded node, which no node uses: its signature
    /// and its slots.
    async fn earlier_with_an_unused_slot(
        fixture: &Fixture,
        metadata: &SlotMetadata,
    ) -> (Hash, EarlierSlots) {
        let repository = &fixture.repository;
        let state = State::new();
        let mut nodes = [0 as NodeID; 3];
        for (seed, (name, node)) in
            (20..).zip(["kept", "changed", "discarded"].iter().zip(&mut nodes))
        {
            let content = Address::zero_context_hash(fixture.leaf(seed).await);
            *node = state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    file_node(name, content),
                    name,
                )
                .await
                .expect("Failed to add a file");
        }
        let [kept, changed, discarded] = nodes;
        lore_revision::state::node_discard_fused(state.clone(), repository.clone(), discarded)
            .await
            .expect("Failed to discard a node");
        set_file_metadata(&state, repository, kept, metadata.kept).await;
        set_file_metadata(&state, repository, changed, metadata.changed_from).await;
        set_file_metadata(&state, repository, discarded, metadata.added).await;
        let signature = state
            .serialize(repository.clone(), &fixture.test_repository.write_token)
            .await
            .expect("Failed to serialize the state");
        (
            signature,
            EarlierSlots {
                changed,
                added: discarded,
            },
        )
    }

    /// The revision `earlier` with the file `added` in the slot of its discarded node, given the
    /// blob [`SlotMetadata::added`], stored and read back.
    async fn later_adding_in_the_unused_slot(
        fixture: &Fixture,
        earlier: Hash,
        slots: &EarlierSlots,
        metadata: &SlotMetadata,
        edit: impl AsyncFnOnce(&Arc<State>),
    ) -> Arc<State> {
        let repository = &fixture.repository;
        let state = State::deserialize(repository.clone(), earlier)
            .await
            .expect("Failed to deserialize the state");
        let content = Address::zero_context_hash(fixture.leaf(30).await);
        let added = state
            .node_add(
                repository.clone(),
                ROOT_NODE,
                file_node("added", content),
                "added",
            )
            .await
            .expect("Failed to add a file");
        assert_eq!(added, slots.added, "the add takes the slot no node uses");
        set_file_metadata(&state, repository, added, metadata.added).await;
        edit(&state).await;
        let signature = state
            .serialize(repository.clone(), &fixture.test_repository.write_token)
            .await
            .expect("Failed to serialize the state");
        State::deserialize(repository.clone(), signature)
            .await
            .expect("Failed to deserialize the state")
    }

    /// Whether the node blocks and the file metadata blocks at index 0 of `from` and `to` differ.
    async fn blocks_changed(
        repository: &Arc<RepositoryContext>,
        from: &State,
        to: &State,
    ) -> (bool, bool) {
        let (from_nodes, from_metadata) = from
            .block_address_lists(repository.clone())
            .await
            .expect("Failed to read the block lists");
        let (to_nodes, to_metadata) = to
            .block_address_lists(repository.clone())
            .await
            .expect("Failed to read the block lists");
        (
            from_nodes.as_type_slice::<Hash>()[0] != to_nodes.as_type_slice::<Hash>()[0],
            from_metadata.as_type_slice::<Hash>()[0] != to_metadata.as_type_slice::<Hash>()[0],
        )
    }

    /// Checks that the blocks at index 0 of the revision `earlier` and of `state_to` change as
    /// `changed` says, node block first, and that the collections [`Collection::New`] and
    /// [`Collection::Recovery`] of `state_to` against `earlier` keep `expected` of the candidates of
    /// `metadata`, reading one metadata blob for each two addresses of `expected`.
    async fn assert_collected(
        fixture: &Fixture,
        earlier: Hash,
        state_to: &Arc<State>,
        metadata: &SlotMetadata,
        changed: (bool, bool),
        expected: &[Address],
    ) {
        let repository = &fixture.repository;
        for collection in [Collection::New, Collection::Recovery] {
            let state_from = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            assert_eq!(
                blocks_changed(repository, &state_from, state_to).await,
                changed
            );
            let tracker = Arc::new(StoreRequestTracker::default());
            let collected = collect_fragments(
                fixture.collecting.clone(),
                state_from,
                state_to.clone(),
                collection,
                tracker.clone(),
            )
            .await
            .unwrap_or_else(|err| panic!("{collection:?} collects: {err:?}"));
            assert_eq!(metadata.among(&collected), expected, "{collection:?}");
            assert_eq!(
                tracker.metadata_reads(),
                expected.len() as u64 / 2,
                "{collection:?}"
            );
        }
    }

    /// The metadata blob of a node added in a slot no node used, which the earlier revision held
    /// for that slot, is collected with the leaf it names where the file metadata block changed,
    /// beside the changed blob of a file of both revisions. The unchanged blob of a file of both
    /// revisions and a blob in a slot no node uses in the later revision are not.
    #[tokio::test]
    async fn the_metadata_of_a_node_added_where_its_file_metadata_block_changed_is_collected() {
        with_fixture(None, |fixture| async move {
            let repository = fixture.repository.clone();
            let metadata = SlotMetadata::new(&fixture).await;
            let (earlier, slots) = earlier_with_an_unused_slot(&fixture, &metadata).await;
            let unused_slot: NodeID = 200;
            let state_to = later_adding_in_the_unused_slot(
                &fixture,
                earlier,
                &slots,
                &metadata,
                async |state| {
                    set_file_metadata(state, &repository, slots.changed, metadata.changed_to).await;
                    set_file_metadata(state, &repository, unused_slot, metadata.unused).await;
                },
            )
            .await;
            let expected = metadata
                .naming(&repository, &[metadata.changed_to, metadata.added])
                .await;
            assert_collected(
                &fixture,
                earlier,
                &state_to,
                &metadata,
                (true, true),
                &expected,
            )
            .await;
        })
        .await;
    }

    /// The metadata blob of a node added in a slot no node used, which the earlier revision held
    /// for that slot, is collected with the leaf it names where the file metadata block is
    /// unchanged and the node block changed. The unchanged blob of a file of both revisions is
    /// not.
    #[tokio::test]
    async fn the_metadata_of_a_node_added_where_its_file_metadata_block_is_unchanged_is_collected()
    {
        with_fixture(None, |fixture| async move {
            let repository = fixture.repository.clone();
            let metadata = SlotMetadata::new(&fixture).await;
            let (earlier, slots) = earlier_with_an_unused_slot(&fixture, &metadata).await;
            let state_to =
                later_adding_in_the_unused_slot(&fixture, earlier, &slots, &metadata, async |_| {})
                    .await;
            let expected = metadata.naming(&repository, &[metadata.added]).await;
            assert_collected(
                &fixture,
                earlier,
                &state_to,
                &metadata,
                (true, false),
                &expected,
            )
            .await;
        })
        .await;
    }

    /// A changed node block whose file metadata block is unchanged, and where no node came into
    /// use in a slot, has no metadata blob collected or read.
    #[tokio::test]
    async fn no_metadata_is_collected_where_only_the_node_block_changed_and_no_node_came_into_use()
    {
        with_fixture(None, |fixture| async move {
            let repository = fixture.repository.clone();
            let metadata = SlotMetadata::new(&fixture).await;
            let (earlier, slots) = earlier_with_an_unused_slot(&fixture, &metadata).await;
            let state_to = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            let content = Address::zero_context_hash(fixture.leaf(31).await);
            state_to
                .node_modify_staged(
                    &repository,
                    slots.changed,
                    &Content {
                        mode: 0o644,
                        size: 10,
                        address: content,
                    },
                )
                .await
                .expect("Failed to modify a file");
            let signature = state_to
                .serialize(repository.clone(), &fixture.test_repository.write_token)
                .await
                .expect("Failed to serialize the state");
            let state_to = State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize the state");
            assert_collected(&fixture, earlier, &state_to, &metadata, (true, false), &[]).await;
        })
        .await;
    }

    /// A changed file metadata block whose node block is unchanged has the blob of the slot that
    /// changed collected, with the leaf it names, and not the blob of a slot no node uses.
    #[tokio::test]
    async fn the_changed_metadata_of_a_node_is_collected_where_its_node_block_is_unchanged() {
        with_fixture(None, |fixture| async move {
            let repository = fixture.repository.clone();
            let metadata = SlotMetadata::new(&fixture).await;
            let (earlier, slots) = earlier_with_an_unused_slot(&fixture, &metadata).await;
            let state_to = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            set_file_metadata(&state_to, &repository, slots.changed, metadata.changed_to).await;
            let signature = state_to
                .serialize(repository.clone(), &fixture.test_repository.write_token)
                .await
                .expect("Failed to serialize the state");
            let state_to = State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize the state");
            let expected = metadata.naming(&repository, &[metadata.changed_to]).await;
            assert_collected(
                &fixture,
                earlier,
                &state_to,
                &metadata,
                (false, true),
                &expected,
            )
            .await;
        })
        .await;
    }

    /// A fragment list both a file's content and its metadata name is loaded once across the two
    /// walks of the collection, and its leaves collected.
    #[tokio::test]
    async fn a_list_two_walks_reach_is_loaded_once() {
        with_fixture(None, |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            let metadata = metadata_naming(&fixture.repository, list).await;
            let collected = fixture
                .collect_with_metadata(&[list], Some(metadata), Collection::New)
                .await
                .expect("the file and its metadata are collected");
            assert_eq!(fixture.loads_of(list), 1);
            for seed in [1, 2] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// Runs `test` on a new [`Fixture`] under an execution context, whose collections read through
    /// a composite of its store and a durable remote whose every read fails, as a store without a
    /// reachable remote fails it.
    async fn with_unreachable_remote_fixture<F, Fut>(test: F)
    where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (remote, _, _) = test_store_create().await.expect("Failed to create stores");
        let remote = HookedImmutableStore::wrap(remote, |call, _, _| match call {
            ImmutableCall::Get | ImmutableCall::GetMetadata | ImmutableCall::Query => {
                Err(lore_storage::StoreError::from(Disconnected))
            }
            _ => Ok(()),
        });
        with_remote_fixture(None, remote, test).await;
    }

    /// Runs `test` on a new [`Fixture`] under an execution context, whose collections read through
    /// a composite of its store, answering queries of at most `max_query_batch` addresses, and a
    /// durable store. A fragment stored through the composite ([`Fixture::put_durably`]) is
    /// answered as durable, one stored in the fixture's store alone ([`Fixture::put`]) as held but
    /// not durable, and one stored in neither as absent.
    async fn with_durable_remote_fixture<F, Fut>(max_query_batch: Option<usize>, test: F)
    where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (remote, _, _) = test_store_create().await.expect("Failed to create stores");
        with_remote_fixture(max_query_batch, remote, test).await;
    }

    /// Runs `test` on a new [`Fixture`] under an execution context, its store answering queries
    /// of at most `max_query_batch` addresses, whose collections read through a composite of its
    /// store and `remote` as the durable store.
    async fn with_remote_fixture<F, Fut>(
        max_query_batch: Option<usize>,
        remote: Arc<dyn lore_storage::ImmutableStore>,
        test: F,
    ) where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let mut fixture =
                    Fixture::new(immutable_store, mutable_store, max_query_batch, None).await;
                let store = CompositeStoreBuilder::default()
                    .with_local("local".to_string(), fixture.repository.immutable_store())
                    .expect("Failed to add the local store")
                    .with_durable("remote".to_string(), remote)
                    .expect("Failed to add the durable store")
                    .build()
                    .expect("Failed to build the composite store");
                fixture.collecting = Arc::new(RepositoryContext::new(
                    default_repository_creation_args(
                        Arc::new(store),
                        fixture.repository.mutable_store.clone(),
                    )
                    .with_path(&fixture.test_repository.path)
                    .with_id(fixture.repository.id)
                    .with_instance_id(fixture.repository.instance_id),
                ));
                test(fixture).await;
            }))
            .await
            .expect("Test task failed");
    }

    /// A list the local store holds, a leaf of which it lacks, fails the collection with the
    /// remote's failure to answer the query of that leaf, for each collection that asks for leaves.
    #[tokio::test]
    async fn a_leaf_query_the_remote_cannot_answer_fails_the_collection() {
        with_unreachable_remote_fixture(|fixture| async move {
            let held = fixture.leaf(1).await;
            let lacked = Address::zero_context_hash(lore_storage::hash_slice(b"never stored"));
            let list = fixture
                .list(&[(held, 0), (lacked.hash, LEAF_SIZE)], 2 * LEAF_SIZE)
                .await;
            for collection in [Collection::New, Collection::Recovery] {
                let err = fixture
                    .collect_as(&[list], collection)
                    .await
                    .expect_err("the remote fails the query of the lacked leaf");
                assert!(err.is_disconnected(), "{collection:?}: {err:?}");
            }
        })
        .await;
    }

    /// A fragment list a read refuses, its offsets out of order, fails the collection rather than
    /// having its entries collected.
    #[tokio::test]
    async fn a_list_a_read_refuses_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let first = fixture.leaf(1).await;
            let second = fixture.leaf(2).await;
            let list = fixture
                .list(&[(first, LEAF_SIZE), (second, 0)], 2 * LEAF_SIZE)
                .await;
            let err = fixture
                .collect(&[list])
                .await
                .expect_err("a list a read refuses");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A tree as deep as a read walks is collected whole, and one a level deeper fails the
    /// collection.
    #[tokio::test]
    async fn a_tree_deeper_than_a_read_walks_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let mut top = fixture.leaf_list(0, 0).await;
            let mut size = 2 * LEAF_SIZE;
            for level in 1..=MAX_FRAGMENT_TREE_DEPTH as u64 {
                let beside = fixture.leaf_list(level * 10, size).await;
                top = fixture
                    .list(&[(top.hash, 0), (beside.hash, size)], size + 2 * LEAF_SIZE)
                    .await;
                size += 2 * LEAF_SIZE;
            }
            let collected = fixture
                .collect(&[top])
                .await
                .expect("a tree a read walks is collected");
            for seed in [0, 1, 80, 81] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }

            let beside = fixture.leaf_list(1000, size).await;
            let deeper = fixture
                .list(&[(top.hash, 0), (beside.hash, size)], size + 2 * LEAF_SIZE)
                .await;
            let err = fixture
                .collect(&[deeper])
                .await
                .expect_err("one level deeper than a read walks");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// The list a chain of `wraps` lists of one entry names, each above the last, the first above
    /// `below`: `below` lies `wraps` levels below the list returned.
    async fn wrapped(fixture: &Fixture, below: Address, wraps: usize) -> Address {
        let mut top = below;
        for _ in 0..wraps {
            top = fixture.list(&[(top.hash, 0)], 2 * LEAF_SIZE).await;
        }
        top
    }

    /// A list of fragment lists one file names, and another names through lists above it, is
    /// expanded again where the deeper reference reaches it, so the list of leaves below it, within
    /// the depth a read walks from the first file, fails the collection from the second.
    #[tokio::test]
    async fn a_list_reached_deeper_than_it_was_expanded_is_checked_at_that_depth() {
        with_fixture(None, |fixture| async move {
            let shared = wrapped(&fixture, fixture.leaf_list(0, 0).await, 4).await;
            let within = wrapped(&fixture, shared, MAX_FRAGMENT_TREE_DEPTH - 4).await;
            let collected = fixture
                .collect(&[shared, within])
                .await
                .expect("a tree a read walks is collected");
            assert!(collected.contains(&Address::zero_context_hash(fixture.leaf(0).await)));

            let deeper = wrapped(&fixture, within, 1).await;
            let err = fixture
                .collect(&[shared, deeper])
                .await
                .expect_err("one level deeper than a read walks");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A list of leaves one walk expanded, which a later walk sharing its lists reaches deeper, is
    /// loaded once: no list lies below it to check against the deeper reference.
    #[tokio::test]
    async fn a_list_of_leaves_reached_deeper_is_loaded_once() {
        with_fixture(None, |fixture| async move {
            let leaves = fixture.leaf_list(0, 0).await;
            let above = wrapped(&fixture, leaves, 3).await;
            let lists = ListsSeen::default();
            for content in [leaves, above] {
                collect_streamed_addresses(
                    fixture.collecting.clone(),
                    futures::stream::iter([Ok(content)]),
                    Collection::New,
                    Arc::new(StoreRequestTracker::default()),
                    &lists,
                )
                .await
                .expect("the content is collected");
            }
            assert_eq!(fixture.loads_of(leaves), 1);
        })
        .await;
    }

    /// Runs a walk of `first` and, once `gate` holds its load of `held`, a walk of `second` sharing
    /// its lists, opening `gate` once that walk has reached `held` deeper, and gives the results of
    /// the walk of `first` and of `second`.
    async fn collect_while_loading(
        fixture: &Fixture,
        gate: &CallGate,
        held: Address,
        first: Address,
        second: Address,
    ) -> (
        Result<Vec<Address>, StateError>,
        Result<Vec<Address>, StateError>,
    ) {
        let lists = ListsSeen::default();
        let walk = |content| {
            collect_streamed_addresses(
                fixture.collecting.clone(),
                futures::stream::iter([Ok(content)]),
                Collection::New,
                Arc::new(StoreRequestTracker::default()),
                &lists,
            )
        };
        let opened = async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while gate.held() < 1 {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the gate holds the first load");
            let (second, ()) = tokio::join!(walk(second), async {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while lists.depth_of(held) == Some(0) {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the second walk reaches the list");
                gate.open();
            });
            second
        };
        tokio::join!(walk(first), opened)
    }

    /// A list of leaves that a walk reaches deeper while another walk sharing its lists loads it
    /// is loaded once, and each of its leaves described or asked for once.
    #[tokio::test]
    async fn a_list_of_leaves_reached_deeper_while_it_loads_is_loaded_once() {
        let listed: Arc<Mutex<Option<Hash>>> = Arc::default();
        let held = listed.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && *held.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let leaves = fixture.leaf_list(0, 0).await;
            let above = wrapped(&fixture, leaves, 3).await;
            *listed.lock().unwrap() = Some(leaves.hash);
            let (first, second) =
                collect_while_loading(&fixture, &gate, leaves, leaves, above).await;
            first.expect("the list is collected");
            second.expect("the list above it is collected");
            assert_eq!(fixture.loads_of(leaves), 1);
            for seed in [0, 1] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                let asked = fixture.calls_of(ImmutableCall::GetMetadata, leaf)
                    + fixture.calls_of(ImmutableCall::Query, leaf);
                assert_eq!(asked, 1, "leaf {seed}");
            }
        })
        .await;
    }

    /// A list that a walk reaches through an entry giving it another window than it covers, while
    /// another walk sharing its lists loads it, fails the collection once the load ends.
    #[tokio::test]
    async fn a_list_named_with_another_window_while_it_loads_fails_the_collection() {
        let listed: Arc<Mutex<Option<Hash>>> = Arc::default();
        let held = listed.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && *held.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let leaves = fixture.leaf_list(0, 0).await;
            let above = fixture.list(&[(leaves.hash, 0)], 3 * LEAF_SIZE).await;
            *listed.lock().unwrap() = Some(leaves.hash);
            let (first, second) =
                collect_while_loading(&fixture, &gate, leaves, leaves, above).await;
            second.expect("the second walk leaves the list to the load in flight");
            let err = first.expect_err("the list covers another window");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A list of fragment lists that a walk reaches deeper while another walk sharing its lists
    /// loads it is expanded again at that depth once the load ends, so the list of leaves below
    /// it, within the depth a read walks from the first walk's input and beyond it from the
    /// second's, fails the first walk, which walks it at that depth.
    #[tokio::test]
    async fn a_list_of_lists_reached_deeper_while_it_loads_is_checked_at_that_depth() {
        let listed: Arc<Mutex<Option<Hash>>> = Arc::default();
        let held = listed.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && *held.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let shared = wrapped(&fixture, fixture.leaf_list(0, 0).await, 4).await;
            let deeper = wrapped(&fixture, shared, MAX_FRAGMENT_TREE_DEPTH - 3).await;
            *listed.lock().unwrap() = Some(shared.hash);
            let (first, second) =
                collect_while_loading(&fixture, &gate, shared, shared, deeper).await;
            second.expect("the second walk leaves the list to the load in flight");
            let err = first.expect_err("one level deeper than a read walks");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A tree diff that fails fails the collection with its failure: a node block of the earlier
    /// revision that the store fails to read fails the diff alone.
    #[tokio::test]
    async fn a_tree_diff_that_fails_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let repository = fixture.repository.clone();
            let token = &fixture.test_repository.write_token;
            let from = State::new();
            let content = fixture.leaf_list(1, 0).await;
            from.node_add(
                repository.clone(),
                ROOT_NODE,
                file_node("first", content),
                "first",
            )
            .await
            .expect("Failed to add a file");
            let earlier = from
                .serialize(repository.clone(), token)
                .await
                .expect("Failed to serialize the state");
            let to = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            let content = fixture.leaf_list(3, 0).await;
            to.node_add(
                repository.clone(),
                ROOT_NODE,
                file_node("second", content),
                "second",
            )
            .await
            .expect("Failed to add a file");
            let later = to
                .serialize(repository.clone(), token)
                .await
                .expect("Failed to serialize the state");
            let from = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            let to = State::deserialize(repository.clone(), later)
                .await
                .expect("Failed to deserialize the state");
            let blocks = from
                .node_block_address_list(repository.clone())
                .await
                .expect("Failed to read the node block list");
            let block = Address::zero_context_hash(blocks.as_type_slice::<Hash>()[0]);
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::Get, block));
            let err = collect_fragments(
                fixture.collecting.clone(),
                from,
                to,
                Collection::New,
                Arc::new(StoreRequestTracker::default()),
            )
            .await
            .expect_err("the tree diff fails");
            assert!(err.is_address_not_found(), "{err:?}");
        })
        .await;
    }

    /// A directory whose read fails fails the collection only once the walk of its sibling
    /// directory has ended: of two revisions of one tree whose directories differ, with the read
    /// of a node block of the earlier revision that only the sibling's walk makes held, the
    /// collection does not end, and it ends with the failed directory's failure only once every
    /// read held has passed. Once the read is held and the failing read refused, the test pauses
    /// 10 ms before it opens the gate, so that a collection that ends before its siblings are
    /// walked has time to show it.
    #[tokio::test]
    async fn a_directory_that_fails_fails_the_collection_once_its_siblings_are_walked() {
        let held: Arc<Mutex<Option<Hash>>> = Arc::default();
        let holds = held.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && *holds.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let repository = fixture.repository.clone();
            let block = |node: NodeID| node as usize / BLOCK_NODE_COUNT;
            let revision = |seed: &'static str| {
                let repository = repository.clone();
                let token = &fixture.test_repository.write_token;
                async move {
                    let state = State::new();
                    let add = |parent: NodeID, (node, name): (Node, String)| {
                        let (state, repository) = (state.clone(), repository.clone());
                        async move {
                            state
                                .node_add(repository, parent, node, &name)
                                .await
                                .expect("Failed to add a node")
                        }
                    };
                    let directory = |name: &str| Node {
                        address: Address::zero_context_hash(Hash::hash_buffer(
                            format!("{seed} {name}").as_bytes(),
                        )),
                        ..super::super::directory(name)
                    };
                    let file = |name: String, seed: u64| {
                        let node = file_node(&name, Address::zero_context_hash(absent_leaf(seed)));
                        (node, name)
                    };
                    let failing = add(ROOT_NODE, (directory("failing"), "failing".into())).await;
                    let sibling = add(ROOT_NODE, (directory("sibling"), "sibling".into())).await;
                    let mut last = sibling;
                    while block(last + 1) == block(sibling) {
                        last = add(ROOT_NODE, file(format!("root-{last}"), u64::from(last))).await;
                    }
                    let below_failing = add(failing, file("file".into(), 0)).await;
                    last = below_failing;
                    while block(last + 1) == block(below_failing) {
                        last = add(failing, file(format!("failing-{last}"), u64::from(last))).await;
                    }
                    let below_sibling = add(sibling, file("file".into(), 1)).await;
                    assert_eq!(block(below_failing), block(sibling) + 1);
                    assert_eq!(block(below_sibling), block(below_failing) + 1);
                    let signature = state
                        .serialize(repository.clone(), token)
                        .await
                        .expect("Failed to serialize the state");
                    (signature, below_failing, below_sibling)
                }
            };
            let (earlier, below_failing, below_sibling) = revision("earlier").await;
            let (later, ..) = revision("later").await;
            let from = State::deserialize(repository.clone(), earlier)
                .await
                .expect("Failed to deserialize the state");
            let to = State::deserialize(repository.clone(), later)
                .await
                .expect("Failed to deserialize the state");
            let blocks = from
                .node_block_address_list(repository.clone())
                .await
                .expect("Failed to read the node block list");
            let blocks = blocks.as_type_slice::<Hash>();
            let refused = Address::zero_context_hash(blocks[block(below_failing)]);
            *held.lock().unwrap() = Some(blocks[block(below_sibling)]);
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::Get, refused));
            let refusals = || fixture.refusals.load(std::sync::atomic::Ordering::SeqCst);
            let opened = std::sync::atomic::AtomicBool::new(false);
            let collected = async {
                let collected = collect_fragments(
                    fixture.collecting.clone(),
                    from,
                    to,
                    Collection::New,
                    Arc::new(StoreRequestTracker::default()),
                )
                .await;
                assert!(
                    opened.load(std::sync::atomic::Ordering::SeqCst),
                    "the collection ends with the gate closed, holding {} calls, {} refusals, {:?}",
                    gate.held(),
                    refusals(),
                    collected
                );
                assert_eq!(
                    gate.held(),
                    0,
                    "the collection ends before the sibling's read"
                );
                collected
            };
            let (collected, ()) = tokio::join!(collected, async {
                let waited = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while gate.held() == 0 || refusals() == 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await;
                assert!(
                    waited.is_ok(),
                    "gate holds {} calls, refused read made {} times",
                    gate.held(),
                    refusals()
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                opened.store(true, std::sync::atomic::Ordering::SeqCst);
                gate.open();
            });
            let err = collected.expect_err("the directory's read fails");
            assert!(err.is_address_not_found(), "{err:?}");
        })
        .await;
    }

    /// A tree diff that fails below a directory whose addresses it has sent fails the collection
    /// ahead of the addresses the walk has not taken: with the walk's descriptions held, one at a
    /// time, while the diff sends more addresses than the walk holds in flight and then fails, the
    /// walk describes fewer than it was sent.
    #[tokio::test]
    async fn a_tree_diff_that_fails_stops_the_walk_ahead_of_the_addresses_sent() {
        let held: Arc<Mutex<(HashSet<Hash>, Option<Hash>)>> = Arc::default();
        let holds = held.clone();
        let gate = CallGate::new(move |call, address| {
            let holds = holds.lock().unwrap();
            match call {
                ImmutableCall::GetMetadata => holds.0.contains(&address.hash),
                ImmutableCall::Get => holds.1 == Some(address.hash),
                _ => false,
            }
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let repository = fixture.repository.clone();
            let state = State::new();
            let add = |parent: NodeID, node: Node, name: String| {
                let (state, repository) = (state.clone(), repository.clone());
                async move {
                    state
                        .node_add(repository, parent, node, &name)
                        .await
                        .expect("Failed to add a node")
                }
            };
            let block = |node: NodeID| node as usize / BLOCK_NODE_COUNT;
            let sub = add(ROOT_NODE, super::super::directory("sub"), "sub".into()).await;
            let mut contents = Vec::new();
            let mut last = sub;
            while contents.len() < 2 * COLLECT_LOOKUPS || block(last + 1) == block(last) {
                let content = Address::zero_context_hash(fixture.leaf(contents.len() as u64).await);
                let name = format!("file-{}", contents.len());
                last = add(ROOT_NODE, file_node(&name, content), name).await;
                contents.push(content);
            }
            let deeper = add(sub, super::super::directory("deeper"), "deeper".into()).await;
            let mut beside = deeper;
            while block(beside + 1) == block(deeper) {
                let name = format!("beside-{beside}");
                let content = Address::zero_context_hash(fixture.leaf(u64::from(beside)).await);
                beside = add(sub, file_node(&name, content), name).await;
            }
            let below = add(
                deeper,
                file_node("below", Address::zero_context_hash(fixture.leaf(0).await)),
                "below".into(),
            )
            .await;
            assert_eq!(block(deeper), block(last) + 1);
            assert_eq!(block(below), block(deeper) + 1);
            let signature = state
                .serialize(repository.clone(), &fixture.test_repository.write_token)
                .await
                .expect("Failed to serialize the state");
            let to = State::deserialize(repository.clone(), signature)
                .await
                .expect("Failed to deserialize the state");
            let blocks = to
                .node_block_address_list(repository.clone())
                .await
                .expect("Failed to read the node block list");
            let blocks = blocks.as_type_slice::<Hash>();
            *held.lock().unwrap() = (
                contents.iter().map(|content| content.hash).collect(),
                Some(blocks[block(deeper)]),
            );
            *fixture.refused.lock().unwrap() = Some((
                ImmutableCall::Get,
                Address::zero_context_hash(blocks[block(below)]),
            ));
            let collected = collect_fragments(
                fixture.collecting.clone(),
                State::new(),
                to,
                Collection::New,
                Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::MIN,
                )),
            );
            let (collected, ()) = tokio::join!(collected, async {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while gate.held() < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the gate holds a description and the read of the directory");
                gate.open();
            });
            let err = collected.expect_err("the tree diff fails");
            assert!(err.is_address_not_found(), "{err:?}");
            let described = contents
                .iter()
                .filter(|&&content| fixture.calls_of(ImmutableCall::GetMetadata, content) > 0)
                .count();
            assert!(described < contents.len(), "{described} contents described");
        })
        .await;
    }

    /// An error the walk's input yields fails the walk with that error once the description in
    /// flight ends, and the list that description finds is not loaded.
    #[tokio::test]
    async fn a_walk_whose_input_fails_stops_at_once() {
        let gate = CallGate::new(|call, _| call == ImmutableCall::GetMetadata);
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
            let lists = ListsSeen::default();
            let walk = collect_streamed_addresses(
                fixture.collecting.clone(),
                futures::stream::poll_fn(move |context| receiver.poll_recv(context)),
                Collection::New,
                Arc::new(StoreRequestTracker::default()),
                &lists,
            );
            let held = gate.clone();
            let (collected, ()) = tokio::join!(walk, async move {
                let gate = held;
                sender
                    .send(Ok(list))
                    .await
                    .expect("the walk takes its input");
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while gate.held() < 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                    sender
                        .send(Err(StateError::from(Disconnected)))
                        .await
                        .expect("the walk takes its input");
                    while sender.capacity() < sender.max_capacity() {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the walk takes the description and the failure");
                gate.open();
            });
            let err = collected.expect_err("the input fails");
            assert!(err.is_disconnected(), "{err:?}");
            assert_eq!(fixture.loads_of(list), 0);
        })
        .await;
    }

    /// An input that yields an address and then an error, both ready, fails the walk with the
    /// error, and the store is never asked to describe the address: the batch the error ends is
    /// not started.
    #[tokio::test]
    async fn a_walk_whose_input_fails_after_an_address_describes_none() {
        with_fixture(None, |fixture| async move {
            let content = Address::zero_context_hash(fixture.leaf(1).await);
            let walked = collect_streamed_addresses(
                fixture.collecting.clone(),
                futures::stream::iter([Ok(content), Err(StateError::from(Disconnected))]),
                Collection::New,
                Arc::new(StoreRequestTracker::default()),
                &ListsSeen::default(),
            )
            .await;
            let err = walked.expect_err("the input fails");
            assert!(err.is_disconnected(), "{err:?}");
            assert_eq!(fixture.calls_of(ImmutableCall::GetMetadata, content), 0);
        })
        .await;
    }

    /// Adds below `parent` of `state` `count` directories, each holding a file of each of
    /// `files` stored leaves of its own, the seeds from `seed`, and returns their addresses.
    async fn add_directories(
        fixture: &Fixture,
        state: &Arc<State>,
        parent: NodeID,
        count: usize,
        files: usize,
        seed: u64,
    ) -> Vec<Address> {
        let repository = &fixture.repository;
        let mut contents = Vec::with_capacity(count * files);
        for index in 0..count {
            let name = format!("directory-{seed}-{index}");
            let directory = state
                .node_add(
                    repository.clone(),
                    parent,
                    super::super::directory(&name),
                    &name,
                )
                .await
                .expect("Failed to add a directory");
            for _ in 0..files {
                let content =
                    Address::zero_context_hash(fixture.leaf(seed + contents.len() as u64).await);
                let name = format!("file-{}", contents.len());
                state
                    .node_add(
                        repository.clone(),
                        directory,
                        file_node(&name, content),
                        &name,
                    )
                    .await
                    .expect("Failed to add a file");
                contents.push(content);
            }
        }
        contents
    }

    /// `state`, stored and read back as a pushed revision is.
    async fn stored(fixture: &Fixture, state: &Arc<State>) -> Arc<State> {
        let signature = state
            .serialize(
                fixture.repository.clone(),
                &fixture.test_repository.write_token,
            )
            .await
            .expect("Failed to serialize the state");
        State::deserialize(fixture.repository.clone(), signature)
            .await
            .expect("Failed to deserialize the state")
    }

    /// The new file addresses a push of `state_to` against an empty revision collects, its tree
    /// diff taking directories from `directories`, bounded by a timeout so that a walker left
    /// waiting fails the test.
    async fn collect_new_files(
        fixture: &Fixture,
        state_to: Arc<State>,
        directories: &Arc<NewFileDirectories>,
    ) -> Result<Vec<Address>, StateError> {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            collect_new_file_addresses(
                fixture.collecting.clone(),
                State::new(),
                state_to,
                Collection::New,
                Arc::new(StoreRequestTracker::default()),
                &ListsSeen::default(),
                directories.clone(),
            ),
        )
        .await
        .expect("the collection ends")
    }

    /// Waits until `ready` holds, under a timeout.
    async fn wait_until(what: &str, ready: impl Fn() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !ready() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// Waits until the tree diff of a collection of a revision of `total` directories, the root
    /// included, taking them from `directories`, has read as many as it reads ahead of a walk whose
    /// descriptions `gate` holds: the root, those whose addresses the walk took, [`NEW_FILE_FEED`]
    /// whose messages are queued and [`NEW_FILE_WALKERS`] whose walkers wait for room. Pauses
    /// 10 ms, so that a tree diff reading more has time to show it, and checks the count again.
    async fn wait_for_walkers_waiting_for_room(
        gate: &CallGate,
        directories: &NewFileDirectories,
        total: usize,
    ) {
        let read = || total - directories.unread();
        let expected = 1 + COLLECT_LOOKUPS + NEW_FILE_FEED + NEW_FILE_WALKERS;
        wait_until("the walkers wait for room in the feed", || {
            gate.held() == COLLECT_LOOKUPS
                && directories.walking() >= NEW_FILE_WALKERS
                && read() >= expected
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(directories.walking(), NEW_FILE_WALKERS);
        assert_eq!(read(), expected, "directories read");
        assert_eq!(gate.held(), COLLECT_LOOKUPS);
    }

    /// A gate holding the descriptions of the addresses `held` holds once set.
    fn description_gate() -> (Arc<CallGate>, Arc<Mutex<HashSet<Hash>>>) {
        let held: Arc<Mutex<HashSet<Hash>>> = Arc::default();
        let holds = held.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::GetMetadata && holds.lock().unwrap().contains(&address.hash)
        });
        (gate, held)
    }

    /// While the walk of the fragments waits for its descriptions, the tree diff of a revision of
    /// more directories of new files than the feed and the walk hold reads no more directories
    /// than the walk takes addresses from, [`NEW_FILE_FEED`] messages queued and one for each of
    /// the [`NEW_FILE_WALKERS`] walkers waiting for room, each walker holding one directory; and
    /// every new file is collected once the descriptions pass.
    #[tokio::test]
    async fn the_tree_diff_reads_a_bounded_number_of_directories_ahead_of_the_walk() {
        let (gate, held) = description_gate();
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let count = COLLECT_LOOKUPS + NEW_FILE_FEED + NEW_FILE_WALKERS + 100;
            let state = State::new();
            let contents = add_directories(&fixture, &state, ROOT_NODE, count, 1, 0).await;
            let state_to = stored(&fixture, &state).await;
            held.lock()
                .unwrap()
                .extend(contents.iter().map(|content| content.hash));
            let directories = Arc::new(NewFileDirectories::default());
            let (collected, ()) =
                tokio::join!(collect_new_files(&fixture, state_to, &directories), async {
                    wait_for_walkers_waiting_for_room(&gate, &directories, count + 1).await;
                    gate.open();
                });
            let collected = collected.expect("every new file is collected");
            assert_eq!(sorted(collected), sorted(contents));
            assert_eq!(Arc::strong_count(&directories), 1, "every walker has ended");
        })
        .await;
    }

    /// A directory of more new files than one message holds sends them all, in messages of at
    /// most [`NEW_FILE_BATCH`] addresses.
    #[tokio::test]
    async fn a_directory_of_more_new_files_than_a_message_holds_is_sent_whole() {
        with_fixture(None, |fixture| async move {
            let state = State::new();
            let contents =
                add_directories(&fixture, &state, ROOT_NODE, 1, 2 * NEW_FILE_BATCH + 1, 0).await;
            let state_to = stored(&fixture, &state).await;
            let (addresses, mut sent) = tokio::sync::mpsc::channel(NEW_FILE_FEED);
            let (failures, mut failed) = tokio::sync::mpsc::unbounded_channel();
            let traversed = collect_new_file_fragments(
                fixture.collecting.clone(),
                State::new(),
                state_to,
                NewFileContents {
                    addresses,
                    failures,
                },
                Arc::new(NewFileDirectories::default()),
            );
            let ((), received) = tokio::join!(traversed, async {
                let mut received = Vec::new();
                while let Some(message) = sent.recv().await {
                    assert!(
                        message.len() <= NEW_FILE_BATCH,
                        "{} addresses",
                        message.len()
                    );
                    received.extend(message);
                }
                received
            });
            assert!(
                failed.try_recv().is_err(),
                "the tree diff records no failure"
            );
            assert_eq!(sorted(received), sorted(contents));
        })
        .await;
    }

    /// A walk of the fragments that fails while the walkers of the tree diff wait for room in the
    /// feed fails the collection with its failure, and every walker ends: the one file of the root
    /// is a fragment list whose load fails, its description held with those of the files of the
    /// directories beside it until the walkers wait.
    #[tokio::test]
    async fn a_walk_that_fails_while_walkers_wait_for_room_ends_every_walker() {
        let (gate, held) = description_gate();
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let state = State::new();
            let failing = fixture.leaf_list(0, 0).await;
            state
                .node_add(
                    fixture.repository.clone(),
                    ROOT_NODE,
                    file_node("failing", failing),
                    "failing",
                )
                .await
                .expect("Failed to add a file");
            let name = "wide";
            let wide = state
                .node_add(
                    fixture.repository.clone(),
                    ROOT_NODE,
                    super::super::directory(name),
                    name,
                )
                .await
                .expect("Failed to add a directory");
            let count = COLLECT_LOOKUPS + NEW_FILE_FEED + NEW_FILE_WALKERS + 100;
            let contents = add_directories(&fixture, &state, wide, count, 1, 1).await;
            let state_to = stored(&fixture, &state).await;
            held.lock().unwrap().extend(
                contents
                    .iter()
                    .chain([&failing])
                    .map(|content| content.hash),
            );
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::Get, failing));
            let directories = Arc::new(NewFileDirectories::default());
            let (collected, ()) =
                tokio::join!(collect_new_files(&fixture, state_to, &directories), async {
                    wait_for_walkers_waiting_for_room(&gate, &directories, count + 2).await;
                    assert_eq!(
                        fixture.calls_of(ImmutableCall::GetMetadata, failing),
                        1,
                        "the description of the failing list is held"
                    );
                    gate.open();
                });
            let err = collected.expect_err("the walk fails");
            assert!(err.is_address_not_found(), "{err:?}");
            assert_eq!(Arc::strong_count(&directories), 1, "every walker has ended");
            assert_eq!(directories.walking(), 0);
        })
        .await;
    }

    /// A collection cancelled while the walkers of its tree diff wait for room in the feed
    /// returns `Cancelled`, and every walker ends.
    #[tokio::test]
    async fn a_collection_cancelled_while_walkers_wait_for_room_ends_every_walker() {
        let (gate, held) = description_gate();
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let count = COLLECT_LOOKUPS + NEW_FILE_FEED + NEW_FILE_WALKERS + 100;
            let state = State::new();
            let contents = add_directories(&fixture, &state, ROOT_NODE, count, 1, 0).await;
            let state_to = stored(&fixture, &state).await;
            held.lock()
                .unwrap()
                .extend(contents.iter().map(|content| content.hash));
            let cancellation = Cancellation::new();
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation.clone()),
            );
            let directories = Arc::new(NewFileDirectories::default());
            let collect: std::pin::Pin<Box<dyn Future<Output = _> + Send + '_>> =
                Box::pin(LORE_CONTEXT.scope(
                    cancelled,
                    collect_new_files(&fixture, state_to, &directories),
                ));
            let (collected, ()) = tokio::join!(collect, async {
                wait_for_walkers_waiting_for_room(&gate, &directories, count + 1).await;
                cancellation.cancel();
                gate.open();
            });
            let err = collected.expect_err("a cancelled collection returns no list");
            assert!(err.is_cancelled(), "{err:?}");
            assert_eq!(Arc::strong_count(&directories), 1, "every walker has ended");
            assert_eq!(directories.walking(), 0);
        })
        .await;
    }

    /// A tree diff cancelled before its first directory, the root, is read sends `Cancelled`, and
    /// no walker reads that directory's children: the store sees no read, though no node block of
    /// the revision is loaded and the feed stays open.
    #[tokio::test]
    async fn a_tree_diff_cancelled_before_a_directory_is_read_reads_none_of_its_children() {
        with_fixture(None, |fixture| async move {
            let state = State::new();
            add_directories(&fixture, &state, ROOT_NODE, 2, 1, 0).await;
            let state_to = stored(&fixture, &state).await;
            fixture.calls.lock().unwrap().clear();
            let cancellation = Cancellation::new();
            cancellation.cancel();
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation),
            );
            let (addresses, mut sent) = tokio::sync::mpsc::channel(NEW_FILE_FEED);
            let (failures, mut failed) = tokio::sync::mpsc::unbounded_channel();
            let directories = Arc::new(NewFileDirectories::default());
            LORE_CONTEXT
                .scope(
                    cancelled,
                    collect_new_file_fragments(
                        fixture.collecting.clone(),
                        State::new(),
                        state_to,
                        NewFileContents {
                            addresses,
                            failures,
                        },
                        directories.clone(),
                    ),
                )
                .await;
            let err = failed.try_recv().expect("the tree diff sends its failure");
            assert!(err.is_cancelled(), "{err:?}");
            assert!(sent.try_recv().is_err(), "no address is sent");
            assert_eq!(
                *fixture.calls.lock().unwrap(),
                vec![],
                "no read of the root's children"
            );
            assert_eq!(Arc::strong_count(&directories), 1, "every walker has ended");
        })
        .await;
    }

    /// A fragment the store describes as a fragment list that loads as a leaf fails the
    /// collection, rather than having its payload taken for a list's entries, though the payload
    /// reads as a list a read accepts.
    #[tokio::test]
    async fn a_fragment_described_as_a_list_that_loads_as_a_leaf_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let references = [
                FragmentReference {
                    hash: fixture.leaf(1).await,
                    offset_content: 0,
                },
                FragmentReference {
                    hash: fixture.leaf(2).await,
                    offset_content: size_of::<FragmentReference>() as u64,
                },
            ];
            let payload = references.as_bytes().to_vec();
            let leaf = Address::zero_context_hash(lore_storage::hash_slice(&payload));
            let fragment = Fragment {
                flags: 0,
                size_payload: payload.len() as u32,
                size_content: payload.len() as u64,
            };
            fixture.put(leaf, fragment, payload).await;
            *fixture.listed.lock().unwrap() = Some(leaf);
            let err = fixture
                .collect(&[leaf])
                .await
                .expect_err("a leaf described as a list");
            assert!(err.is_internal(), "{err:?}");
            assert_eq!(fixture.loads_of(leaf), 1);
        })
        .await;
    }

    /// An entry the store describes as a leaf, in a list whose first entry is a fragment list, fails
    /// the collection, as a read refuses a list naming fragments of two tiers.
    #[tokio::test]
    async fn a_leaf_among_fragment_lists_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let sublist = fixture.leaf_list(1, 0).await;
            let leaf = fixture.leaf(3).await;
            let top = fixture
                .list(&[(sublist.hash, 0), (leaf, 2 * LEAF_SIZE)], 3 * LEAF_SIZE)
                .await;
            let err = fixture
                .collect(&[top])
                .await
                .expect_err("a leaf among fragment lists");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A sublist that does not cover the content window of the entry naming it, starting elsewhere
    /// or expanding to another size, fails the collection.
    #[tokio::test]
    async fn a_sublist_that_does_not_cover_its_entry_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let first = fixture.leaf_list(1, 0).await;
            for (offset, size) in [
                (3 * LEAF_SIZE, 2 * LEAF_SIZE),
                (2 * LEAF_SIZE, 3 * LEAF_SIZE),
            ] {
                let second = fixture.leaf_list(10 + offset + size, offset).await;
                let top = fixture
                    .list(
                        &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                        2 * LEAF_SIZE + size,
                    )
                    .await;
                let err = fixture
                    .collect(&[top])
                    .await
                    .expect_err("a sublist that does not cover its entry");
                assert!(err.is_internal(), "{offset}, {size}: {err:?}");
            }
        })
        .await;
    }

    /// A list one entry names where it covers its window, and another entry names with another
    /// window, fails the collection whether the list was first reached through either entry or
    /// given alone.
    #[tokio::test]
    async fn a_list_named_with_another_window_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let shared = fixture.leaf_list(1, 0).await;
            let beside = fixture.leaf_list(3, 2 * LEAF_SIZE).await;
            let covered = fixture
                .list(
                    &[(shared.hash, 0), (beside.hash, 2 * LEAF_SIZE)],
                    4 * LEAF_SIZE,
                )
                .await;
            let before = fixture.leaf_list(5, 0).await;
            let elsewhere = fixture
                .list(
                    &[(before.hash, 0), (shared.hash, 2 * LEAF_SIZE)],
                    4 * LEAF_SIZE,
                )
                .await;
            for contents in [
                [covered, elsewhere],
                [elsewhere, covered],
                [shared, elsewhere],
            ] {
                let err = fixture
                    .collect(&contents)
                    .await
                    .expect_err("a list named with another window");
                assert!(err.is_internal(), "{err:?}");
            }
        })
        .await;
    }

    /// A fragment the store fails to describe fails the collection, rather than being taken for a
    /// leaf whose list entries are never collected.
    #[tokio::test]
    async fn a_fragment_the_store_fails_to_describe_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::GetMetadata, list));
            let err = fixture
                .collect(&[list])
                .await
                .expect_err("the store fails to describe the list");
            assert!(err.is_disconnected(), "{err:?}");
        })
        .await;
    }

    /// The addresses a [`Collection::Recovery`] walk of `contents` alone keeps through
    /// `repository`, sorted, run under an execution context.
    async fn recovery_walk_with_remote(
        repository: &Arc<RepositoryContext>,
        contents: &[Address],
    ) -> Result<Vec<Address>, StateError> {
        let lists = ListsSeen::default();
        crate::immutable::session_tests::under_execution_context(|| {
            collect_streamed_addresses(
                repository.clone(),
                futures::stream::iter(contents.iter().copied().map(Ok)),
                Collection::Recovery,
                Arc::new(StoreRequestTracker::default()),
                &lists,
            )
        })
        .await
        .map(sorted)
    }

    /// A fragment the local store lacks, whose description the remote cannot give, its connection
    /// failed as `Disconnected`, fails a recovery walk with that failure, rather than being taken
    /// for a leaf whose list entries are never collected.
    #[tokio::test]
    async fn a_fragment_the_remote_cannot_describe_fails_a_recovery_walk() {
        let repository = lore_revision::test_util::context_with_state(
            lore_revision::repository::RemoteState::Failed(lore_transport::ProtocolError::from(
                Disconnected,
            )),
        )
        .await;
        let lacked = Address::zero_context_hash(absent_leaf(1));

        let err = recovery_walk_with_remote(&repository, &[lacked])
            .await
            .expect_err("the remote cannot describe the lacked fragment");

        assert!(err.is_disconnected(), "{err:?}");
    }

    /// A fragment that neither the local store nor the remote holds is collected alone by a
    /// recovery walk.
    #[tokio::test]
    async fn a_fragment_the_remote_lacks_is_collected_by_a_recovery_walk() {
        let peer = lore_transport::test_util::MemoryPeer::new();
        let repository = lore_revision::test_util::context_with_state(
            lore_revision::repository::RemoteState::Connected(
                lore_transport::Connection::detached(vec![peer]),
            ),
        )
        .await;
        let lacked = Address::zero_context_hash(absent_leaf(1));

        let walked = recovery_walk_with_remote(&repository, &[lacked]).await;

        assert_eq!(walked.expect("the remote answers"), vec![lacked]);
    }

    /// A fragment the local store lacks is collected alone by a recovery walk without a remote.
    #[tokio::test]
    async fn a_fragment_without_a_remote_is_collected_by_a_recovery_walk() {
        let repository = lore_revision::test_util::context_with_state(
            lore_revision::repository::RemoteState::Offline,
        )
        .await;
        let lacked = Address::zero_context_hash(absent_leaf(1));

        let walked = recovery_walk_with_remote(&repository, &[lacked]).await;

        assert_eq!(walked.expect("no remote to ask"), vec![lacked]);
    }

    /// A fragment list the local store lacks and the remote holds has its entries collected by a
    /// recovery walk, beside the list.
    #[tokio::test]
    async fn a_list_the_remote_holds_has_its_entries_collected_by_a_recovery_walk() {
        let peer = lore_transport::test_util::MemoryPeer::new();
        let repository = lore_revision::test_util::context_with_state(
            lore_revision::repository::RemoteState::Connected(
                lore_transport::Connection::detached(vec![peer.clone()]),
            ),
        )
        .await;
        let leaves = [absent_leaf(1), absent_leaf(2)];
        let (entries, size_content) = leaf_entries(&leaves, 0);
        let (list, fragment, payload) = list_fragment(&entries, size_content);
        peer.session(repository.id)
            .put(list, fragment, Some(Bytes::from(payload)))
            .await
            .expect("the peer takes the list");

        let walked = recovery_walk_with_remote(&repository, &[list]).await;

        let mut expected = addresses_of(&leaves);
        expected.push(list);
        assert_eq!(walked.expect("the remote answers"), sorted(expected));
    }

    /// A query of the leaves of a list that the store fails fails the collection, rather than
    /// leaving those leaves uncollected.
    #[tokio::test]
    async fn a_leaf_query_the_store_fails_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            let second = Address::zero_context_hash(fixture.leaf(2).await);
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::Query, second));
            let err = fixture
                .collect(&[list])
                .await
                .expect_err("the store fails the query of a leaf");
            assert!(err.is_disconnected(), "{err:?}");
        })
        .await;
    }

    /// A fragment list many files name is loaded once, and its leaves are collected.
    #[tokio::test]
    async fn a_list_many_files_name_is_loaded_once() {
        with_fixture(None, |fixture| async move {
            let shared = fixture.leaf_list(1, 0).await;
            let collected = fixture
                .collect(&[shared; 32])
                .await
                .expect("the files are collected");
            assert_eq!(fixture.loads_of(shared), 1);
            for seed in [1, 2] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// The leaves of a list longer than the store's largest query are asked for in queries the
    /// store takes, once each: the first is described to take the tier of the list's entries, and
    /// each other is asked for.
    #[tokio::test]
    async fn the_leaves_of_a_list_are_asked_for_within_the_store_query_limit() {
        const LIMIT: usize = 4;
        with_fixture(Some(LIMIT), |fixture| async move {
            let mut entries = Vec::new();
            for seed in 0..(3 * LIMIT as u64 + 1) {
                entries.push((fixture.leaf(seed).await, seed * LEAF_SIZE));
            }
            let list = fixture
                .list(&entries, entries.len() as u64 * LEAF_SIZE)
                .await;
            let collected = fixture
                .collect(&[list])
                .await
                .expect("a list longer than a query is collected");
            for (index, &(hash, _)) in entries.iter().enumerate() {
                let leaf = Address::zero_context_hash(hash);
                assert!(collected.contains(&leaf));
                assert_eq!(
                    fixture.calls_of(ImmutableCall::Query, leaf),
                    usize::from(index > 0)
                );
                assert_eq!(
                    fixture.calls_of(ImmutableCall::GetMetadata, leaf),
                    usize::from(index == 0)
                );
            }
        })
        .await;
    }

    /// The first entry of a list of fragment lists, described to take the tier of the list's
    /// entries, is described once, and its leaves collected.
    #[tokio::test]
    async fn the_first_sublist_of_a_list_is_described_once() {
        with_fixture(None, |fixture| async move {
            let first = fixture.leaf_list(1, 0).await;
            let second = fixture.leaf_list(3, 2 * LEAF_SIZE).await;
            let top = fixture
                .list(
                    &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                    4 * LEAF_SIZE,
                )
                .await;
            let collected = fixture
                .collect(&[top])
                .await
                .expect("the list is collected");
            assert_eq!(fixture.calls_of(ImmutableCall::GetMetadata, first), 1);
            assert_eq!(fixture.calls_of(ImmutableCall::GetMetadata, second), 1);
            for seed in [1, 2, 3, 4] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// The leaves of a list holding holes are each asked for once, in queries the store takes, and
    /// none is described: the holes make the list a list of leaves.
    #[tokio::test]
    async fn the_leaves_beside_holes_are_each_asked_for_once() {
        const LIMIT: usize = 4;
        with_fixture(Some(LIMIT), |fixture| async move {
            let mut entries = Vec::new();
            let mut leaves = Vec::new();
            for index in 0..(4 * LIMIT as u64 + 1) {
                let hash = if index % 2 == 0 {
                    let hash = fixture.leaf(index).await;
                    leaves.push(Address::zero_context_hash(hash));
                    hash
                } else {
                    Hash::default()
                };
                entries.push((hash, index * LEAF_SIZE));
            }
            let list = fixture
                .list(&entries, entries.len() as u64 * LEAF_SIZE)
                .await;
            let collected = fixture
                .collect(&[list])
                .await
                .expect("a list holding holes is collected");
            for leaf in leaves {
                assert!(collected.contains(&leaf));
                assert_eq!(fixture.calls_of(ImmutableCall::Query, leaf), 1);
                assert_eq!(fixture.calls_of(ImmutableCall::GetMetadata, leaf), 0);
            }
        })
        .await;
    }

    /// A leaf a list names in every entry is collected, described once for the first entry, asked
    /// for once for each other entry, and never read.
    #[tokio::test]
    async fn a_leaf_a_list_repeats_is_asked_for_once_for_each_entry() {
        const ENTRIES: u64 = 2000;
        with_fixture(None, |fixture| async move {
            let leaf = fixture.leaf(1).await;
            let entries: Vec<(Hash, u64)> = (0..ENTRIES)
                .map(|index| (leaf, index * LEAF_SIZE))
                .collect();
            let list = fixture.list(&entries, ENTRIES * LEAF_SIZE).await;
            let collected = fixture
                .collect(&[list])
                .await
                .expect("a repeated leaf is collected");
            let leaf = Address::zero_context_hash(leaf);
            assert!(collected.contains(&leaf));
            assert_eq!(
                fixture.calls_of(ImmutableCall::Query, leaf),
                ENTRIES as usize - 1
            );
            assert_eq!(fixture.calls_of(ImmutableCall::GetMetadata, leaf), 1);
            assert_eq!(fixture.loads_of(leaf), 0);
        })
        .await;
    }

    /// A collection that keeps every address collects the leaves of a list without asking for
    /// them, describing only the first.
    #[tokio::test]
    async fn a_collection_of_every_address_asks_for_no_leaf() {
        with_fixture(None, |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            let collected = fixture
                .collect_as(&[list], Collection::All)
                .await
                .expect("the list is collected");
            let mut described = 0;
            for seed in [1, 2] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
                described += fixture.calls_of(ImmutableCall::GetMetadata, leaf);
            }
            assert_eq!(described, 1);
            assert!(
                !fixture
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(call, _)| *call == ImmutableCall::Query)
            );
        })
        .await;
    }

    /// A list of leaves holding no hole, an entry of which spans more than a fragment, fails the
    /// collection as a read of it fails.
    #[tokio::test]
    async fn a_list_of_leaves_with_an_entry_wider_than_a_fragment_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let wide = lore_storage::FRAGMENT_SIZE_THRESHOLD as u64 + 1;
            let first = fixture.leaf(1).await;
            let second = fixture.leaf(2).await;
            let list = fixture
                .list(&[(first, 0), (second, wide)], wide + LEAF_SIZE)
                .await;
            let err = fixture
                .collect(&[list])
                .await
                .expect_err("an entry wider than a fragment");
            assert!(err.is_internal(), "{err:?}");
        })
        .await;
    }

    /// A list the store describes and fails to load fails the collection, rather than being
    /// collected without its entries.
    #[tokio::test]
    async fn a_list_that_does_not_load_fails_the_collection() {
        with_fixture(None, |fixture| async move {
            let list = fixture.leaf_list(1, 0).await;
            *fixture.refused.lock().unwrap() = Some((ImmutableCall::Get, list));
            let err = fixture
                .collect(&[list])
                .await
                .expect_err("the list does not load");
            assert!(err.is_address_not_found(), "{err:?}");
        })
        .await;
    }

    /// A sublist many lists name is loaded once, and the leaves of every list are collected.
    #[tokio::test]
    async fn a_sublist_many_lists_name_is_loaded_once() {
        const LISTS: u64 = 32;
        with_fixture(None, |fixture| async move {
            let shared = fixture.leaf_list(1, 0).await;
            let mut tops = Vec::new();
            for index in 0..LISTS {
                let own = fixture.leaf_list(100 + 2 * index, 2 * LEAF_SIZE).await;
                tops.push(
                    fixture
                        .list(
                            &[(shared.hash, 0), (own.hash, 2 * LEAF_SIZE)],
                            4 * LEAF_SIZE,
                        )
                        .await,
                );
            }
            let collected = fixture
                .collect(&tops)
                .await
                .expect("the lists are collected");
            assert_eq!(fixture.loads_of(shared), 1);
            for seed in [1, 2, 100, 101, 100 + 2 * (LISTS - 1), 101 + 2 * (LISTS - 1)] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// A walk given more contents than it looks up at once, naming more lists than it holds and
    /// more leaves than it asks for at once, collects every leaf, each asked for once.
    #[tokio::test]
    async fn a_walk_past_its_in_flight_limits_collects_every_leaf() {
        const FILES: u64 = 1100;
        const WIDE: u64 = 300;
        with_fixture(Some(4), |fixture| async move {
            let mut contents = Vec::new();
            for index in 0..FILES {
                contents.push(fixture.leaf_list(2 * index, 0).await);
            }
            let mut entries = Vec::new();
            for index in 0..WIDE {
                entries.push((fixture.leaf(10_000 + index).await, index * LEAF_SIZE));
            }
            contents.push(fixture.list(&entries, WIDE * LEAF_SIZE).await);
            let collected = fixture
                .collect(&contents)
                .await
                .expect("the contents are collected");
            let leaves = (0..2 * FILES).chain(10_000..10_000 + WIDE);
            for seed in leaves {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
                assert_eq!(
                    fixture.calls_of(ImmutableCall::Query, leaf)
                        + fixture.calls_of(ImmutableCall::GetMetadata, leaf),
                    1,
                    "leaf {seed}"
                );
            }
        })
        .await;
    }

    /// A collection cancelled while it loads one of more lists than it holds at once stops
    /// spawning, drains its tasks and returns `Cancelled` rather than a short list.
    #[tokio::test]
    async fn a_collection_cancelled_part_way_returns_no_list() {
        with_fixture(None, |fixture| async move {
            let mut contents = Vec::new();
            for index in 0..64 {
                contents.push(fixture.leaf_list(2 * index, 0).await);
            }
            let cancellation = Cancellation::new();
            *fixture.cancelling.lock().unwrap() =
                Some((ImmutableCall::Get, contents[0], cancellation.clone()));
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation),
            );
            let err = LORE_CONTEXT
                .scope(cancelled, fixture.collect(&contents))
                .await
                .expect_err("a cancelled collection returns no list");
            assert!(err.is_cancelled(), "{err:?}");
            assert_eq!(fixture.loads_of(contents[0]), 1);
        })
        .await;
    }

    /// A walk whose description is cancelled before its lookup fails as cancelled, though a
    /// [`no_cancel`](lore_revision::runtime::no_cancel) guard the call takes before the walk ends
    /// makes the walk's last checks pass, rather than returning without that description.
    #[tokio::test]
    async fn a_description_cancelled_before_its_lookup_fails_the_walk() {
        let gated: Arc<Mutex<Option<Hash>>> = Arc::default();
        let holding = gated.clone();
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::GetMetadata && *holding.lock().unwrap() == Some(address.hash)
        });
        with_gated_fixture(None, Some(gate.clone()), |fixture| async move {
            let mut contents = Vec::new();
            for seed in 0..(DESCRIBE_BATCH as u64 + 2) {
                contents.push(Address::zero_context_hash(fixture.leaf(seed).await));
            }
            contents.sort_unstable();
            *gated.lock().unwrap() = Some(contents[0].hash);
            let cancellation = Cancellation::new();
            *fixture.cancelling.lock().unwrap() = Some((
                ImmutableCall::GetMetadata,
                contents[DESCRIBE_BATCH],
                cancellation.clone(),
            ));
            let cancelled = Arc::new(
                lore_revision::interface::ExecutionContext::new_client(
                    lore_revision::interface::LoreGlobalArgs::default(),
                    lore_revision::relay::EventDispatcher::no_dispatch(),
                )
                .with_cancellation(cancellation.clone()),
            );
            let collect: std::pin::Pin<Box<dyn Future<Output = _> + Send + '_>> =
                Box::pin(LORE_CONTEXT.scope(
                    cancelled.clone(),
                    collect_new_content_fragments(fixture.collecting.clone(), &contents),
                ));
            let (collected, _guard) = tokio::join!(collect, async {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while gate.held() == 0 || !cancellation.is_cancelled() {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the gate holds a description and the call is cancelled");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                let guard =
                    LORE_CONTEXT.scope(cancelled, async { lore_revision::runtime::no_cancel() });
                let guard = guard.await;
                gate.open();
                guard
            });
            let err = collected.expect_err("a walk missing a description fails");
            assert!(err.is_cancelled(), "{err:?}");
        })
        .await;
    }

    /// A list of fragment lists whose first sublist the store lacks, as a push stopped part way
    /// leaves it, is collected with that sublist and with the leaves of the sublists it holds.
    #[tokio::test]
    async fn a_list_of_lists_missing_its_first_sublist_is_collected() {
        with_fixture(None, |fixture| async move {
            let absent = Address::zero_context_hash(lore_storage::hash_slice(b"absent sublist"));
            let held = fixture.leaf_list(3, 2 * LEAF_SIZE).await;
            let top = fixture
                .list(
                    &[(absent.hash, 0), (held.hash, 2 * LEAF_SIZE)],
                    4 * LEAF_SIZE,
                )
                .await;
            let collected = fixture
                .collect(&[top])
                .await
                .expect("a list of lists missing a sublist");
            assert!(
                collected.contains(&absent),
                "the absent sublist is collected"
            );
            for seed in [3, 4] {
                let leaf = Address::zero_context_hash(fixture.leaf(seed).await);
                assert!(collected.contains(&leaf), "leaf {seed} is collected");
            }
        })
        .await;
    }

    /// A list of one entry, which a read accepts and an older writer stored, is collected with its
    /// leaf.
    #[tokio::test]
    async fn a_list_of_one_entry_is_collected() {
        with_fixture(None, |fixture| async move {
            let leaf = fixture.leaf(1).await;
            let list = fixture.list(&[(leaf, 0)], LEAF_SIZE).await;
            let collected = fixture
                .collect(&[list])
                .await
                .expect("a list a read accepts");
            assert!(collected.contains(&Address::zero_context_hash(leaf)));
            assert!(collected.contains(&list));
        })
        .await;
    }

    /// The collections that ask the store for leaves, each keeping exactly what the store holds
    /// no durable full match for.
    const ASKING: [Collection; 2] = [Collection::New, Collection::Recovery];

    /// How many leaves one query of [`with_durable_remote_fixture`] names in the tests of a list
    /// longer than a query.
    const QUERY_LIMIT: usize = 4;

    /// The places of a list of `3 * QUERY_LIMIT + 2` leaves to leave without a durable leaf: the
    /// first entry, which the walk takes the tier of the list from, a middle entry, the last, the
    /// last of one query and the first of the next (the first entry is described, so the queries
    /// start at the second), and all of them at once.
    fn places_beside_durable_leaves() -> [Vec<usize>; 5] {
        [
            vec![0],
            vec![7],
            vec![3 * QUERY_LIMIT + 1],
            vec![QUERY_LIMIT, QUERY_LIMIT + 1],
            vec![0, QUERY_LIMIT, QUERY_LIMIT + 1, 7, 3 * QUERY_LIMIT + 1],
        ]
    }

    /// The durable leaves of a list of `3 * QUERY_LIMIT + 2` entries from the seed `first`.
    async fn leaves_longer_than_a_query(fixture: &Fixture, first: u64) -> Vec<Hash> {
        fixture.durable_leaves(first, 3 * QUERY_LIMIT + 2).await
    }

    /// A durable list longer than a query, every leaf durable except the absent leaves at each
    /// set of places: the walks asking for leaves keep exactly the absent leaves, and a walk of
    /// every address keeps the list and every leaf.
    #[tokio::test]
    async fn a_list_longer_than_a_query_keeps_exactly_its_absent_leaves() {
        with_durable_remote_fixture(Some(QUERY_LIMIT), |fixture| async move {
            for (case, places) in places_beside_durable_leaves().into_iter().enumerate() {
                let seed = case as u64 * 100;
                let mut leaves = leaves_longer_than_a_query(&fixture, seed).await;
                for &place in &places {
                    leaves[place] = absent_leaf(seed + place as u64);
                }
                let list = fixture.durable_list_of(&leaves, 0).await;
                let absent = sorted(
                    places
                        .iter()
                        .map(|&place| leaves[place])
                        .map(Address::zero_context_hash)
                        .collect(),
                );
                for collection in ASKING {
                    assert_eq!(
                        fixture.walk(&[list], collection).await,
                        absent,
                        "{collection:?}, absent at {places:?}"
                    );
                }
                let mut every = addresses_of(&leaves);
                every.push(list);
                assert_eq!(
                    fixture.walk(&[list], Collection::All).await,
                    sorted(every),
                    "absent at {places:?}"
                );
            }
        })
        .await;
    }

    /// A durable list longer than a query, every leaf durable except leaves held but not durably
    /// at each set of places: the walks asking for leaves keep exactly those leaves.
    #[tokio::test]
    async fn a_list_longer_than_a_query_keeps_exactly_its_leaves_held_not_durably() {
        with_durable_remote_fixture(Some(QUERY_LIMIT), |fixture| async move {
            for (case, places) in places_beside_durable_leaves().into_iter().enumerate() {
                let seed = case as u64 * 100;
                let mut leaves = leaves_longer_than_a_query(&fixture, seed).await;
                for &place in &places {
                    leaves[place] = fixture.leaf(seed + 50 + place as u64).await;
                }
                let list = fixture.durable_list_of(&leaves, 0).await;
                let held = sorted(
                    places
                        .iter()
                        .map(|&place| leaves[place])
                        .map(Address::zero_context_hash)
                        .collect(),
                );
                for collection in ASKING {
                    assert_eq!(
                        fixture.walk(&[list], collection).await,
                        held,
                        "{collection:?}, held not durably at {places:?}"
                    );
                }
                let mut every = addresses_of(&leaves);
                every.push(list);
                assert_eq!(
                    fixture.walk(&[list], Collection::All).await,
                    sorted(every),
                    "held not durably at {places:?}"
                );
            }
        })
        .await;
    }

    /// The leaves of three durable sublists of three leaves from the seed `first`, each sublist
    /// covering its own part of the content.
    async fn three_sublists_of_leaves(fixture: &Fixture, first: u64) -> [Vec<Hash>; 3] {
        [
            fixture.durable_leaves(first, 3).await,
            fixture.durable_leaves(first + 3, 3).await,
            fixture.durable_leaves(first + 6, 3).await,
        ]
    }

    /// The durable list of `sublists`, each covering three leaves after the last.
    async fn durable_list_of_sublists(fixture: &Fixture, sublists: &[Hash; 3]) -> Address {
        let width = 3 * LEAF_SIZE;
        fixture
            .durable_list(
                &[
                    (sublists[0], 0),
                    (sublists[1], width),
                    (sublists[2], 2 * width),
                ],
                3 * width,
            )
            .await
    }

    /// A durable list of durable lists whose second sublist names one absent leaf: the walks
    /// asking for leaves keep exactly that leaf, and a walk of every address keeps every list and
    /// leaf.
    #[tokio::test]
    async fn an_absent_leaf_under_a_later_sublist_is_kept_alone() {
        with_durable_remote_fixture(None, |fixture| async move {
            let mut leaves = three_sublists_of_leaves(&fixture, 0).await;
            leaves[1][1] = absent_leaf(1);
            let mut sublists = [Hash::default(); 3];
            for (index, leaves) in leaves.iter().enumerate() {
                sublists[index] = fixture
                    .durable_list_of(leaves, index as u64 * 3 * LEAF_SIZE)
                    .await
                    .hash;
            }
            let top = durable_list_of_sublists(&fixture, &sublists).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[top], collection).await,
                    vec![Address::zero_context_hash(leaves[1][1])],
                    "{collection:?}"
                );
            }
            let mut every = addresses_of(&leaves.concat());
            every.extend(addresses_of(&sublists));
            every.push(top);
            assert_eq!(fixture.walk(&[top], Collection::All).await, sorted(every));
        })
        .await;
    }

    /// A durable list of lists whose second sublist is absent, the others durable with durable
    /// leaves: the walks asking for leaves keep exactly that sublist.
    #[tokio::test]
    async fn an_absent_later_sublist_is_kept_alone() {
        with_durable_remote_fixture(None, |fixture| async move {
            let leaves = three_sublists_of_leaves(&fixture, 0).await;
            let mut sublists = [Hash::default(); 3];
            for index in [0, 2] {
                sublists[index] = fixture
                    .durable_list_of(&leaves[index], index as u64 * 3 * LEAF_SIZE)
                    .await
                    .hash;
            }
            sublists[1] = absent_leaf(1);
            let top = durable_list_of_sublists(&fixture, &sublists).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[top], collection).await,
                    vec![Address::zero_context_hash(sublists[1])],
                    "{collection:?}"
                );
            }
            let mut every = addresses_of(&[leaves[0].as_slice(), &leaves[2]].concat());
            every.extend(addresses_of(&sublists));
            every.push(top);
            assert_eq!(fixture.walk(&[top], Collection::All).await, sorted(every));
        })
        .await;
    }

    /// A durable list holding holes, with one absent leaf beside them and the other leaves
    /// durable, the absent leaf first or among the others: the walks asking for leaves keep
    /// exactly the absent leaf, and a walk of every address the list and each leaf.
    #[tokio::test]
    async fn an_absent_leaf_beside_holes_is_kept_alone() {
        with_durable_remote_fixture(None, |fixture| async move {
            let hole = Hash::default();
            for absent_at in [0, 2] {
                let seed = absent_at as u64 * 10;
                let durable = fixture.durable_leaves(seed, 3).await;
                let absent = absent_leaf(seed);
                let mut leaves = vec![durable[0], hole, durable[1], hole, durable[2]];
                leaves[absent_at] = absent;
                let list = fixture.durable_list_of(&leaves, 0).await;
                for collection in ASKING {
                    assert_eq!(
                        fixture.walk(&[list], collection).await,
                        vec![Address::zero_context_hash(absent)],
                        "{collection:?}, absent at {absent_at}"
                    );
                }
                let mut every: Vec<Address> = addresses_of(&leaves)
                    .into_iter()
                    .filter(|address| !address.hash.is_zero())
                    .collect();
                every.push(list);
                assert_eq!(
                    fixture.walk(&[list], Collection::All).await,
                    sorted(every),
                    "absent at {absent_at}"
                );
            }
        })
        .await;
    }

    /// A durable list of durable leaves and one absent leaf, which two inputs of one walk name:
    /// the list is followed into once, so the walks asking for leaves keep the absent leaf once,
    /// and a walk of every address keeps the list once for each input and each leaf once.
    #[tokio::test]
    async fn a_list_two_inputs_name_keeps_its_absent_leaf_once() {
        with_durable_remote_fixture(None, |fixture| async move {
            let mut leaves = fixture.durable_leaves(0, 3).await;
            leaves[1] = absent_leaf(1);
            let list = fixture.durable_list_of(&leaves, 0).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[list, list], collection).await,
                    vec![Address::zero_context_hash(leaves[1])],
                    "{collection:?}"
                );
            }
            let mut every = addresses_of(&leaves);
            every.extend([list, list]);
            assert_eq!(
                fixture.walk(&[list, list], Collection::All).await,
                sorted(every)
            );
        })
        .await;
    }

    /// A revision stored durably whose two files name one durable list with one absent leaf, or
    /// whose file's content and file metadata both name it: a push collects exactly the absent
    /// leaf, and none of the durable fragments of the revision or its content, but for the file
    /// metadata block, which a collection keeps wherever it differs from the block it is compared
    /// with, whatever the store holds.
    #[tokio::test]
    async fn a_list_two_files_or_a_file_and_its_metadata_name_keeps_only_its_absent_leaf() {
        with_durable_remote_fixture(None, |fixture| async move {
            let mut leaves = fixture.durable_leaves(0, 3).await;
            leaves[2] = absent_leaf(2);
            let list = fixture.durable_list_of(&leaves, 0).await;
            let absent = vec![Address::zero_context_hash(leaves[2])];
            let metadata = metadata_naming(&fixture.collecting, list).await;
            for collection in ASKING {
                let collected = fixture
                    .collect_durable_revision(&[list, list], None, collection)
                    .await
                    .expect("two files naming the list are collected");
                assert_eq!(collected, absent, "{collection:?}, two files");
                let described = fixture
                    .revision_holding(&fixture.collecting, &[list], Some(metadata))
                    .await;
                let (_, metadata_blocks) = described
                    .block_address_lists(fixture.collecting.clone())
                    .await
                    .expect("the block lists");
                let mut kept = absent.clone();
                kept.extend(addresses_of(metadata_blocks.as_type_slice::<Hash>()));
                let collected = fixture
                    .collect_revision(described, collection)
                    .await
                    .expect("a file and its metadata naming the list are collected");
                assert_eq!(
                    collected,
                    sorted(kept),
                    "{collection:?}, a file and its metadata"
                );
            }
            let collected = fixture
                .collect_durable_revision(&[list], Some(metadata), Collection::All)
                .await
                .expect("a file and its metadata naming the list are collected");
            for address in addresses_of(&leaves).into_iter().chain([list]) {
                assert!(collected.contains(&address), "{address} is collected");
            }
        })
        .await;
    }

    /// A push of a wide and deep tree, every fragment of it durable but the content of each of
    /// its files, absent, collects every new file of the tree, each of 50 collections on a
    /// multi-thread runtime compared with the exact set: the collection waits for the walk of
    /// every directory before it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wide_and_deep_tree_of_absent_files_collects_exactly_their_content() {
        const TOP: usize = 20;
        const BELOW: usize = 10;
        const FILES: usize = 3;
        with_durable_remote_fixture(None, |fixture| async move {
            let repository = fixture.collecting.clone();
            let state = State::new();
            let mut expected = Vec::new();
            for top in 0..TOP {
                let name = format!("top-{top}");
                let top_node = state
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        super::super::directory(&name),
                        &name,
                    )
                    .await
                    .expect("Failed to add a directory");
                for below in 0..BELOW {
                    let name = format!("below-{below}");
                    let below_node = state
                        .node_add(
                            repository.clone(),
                            top_node,
                            super::super::directory(&name),
                            &name,
                        )
                        .await
                        .expect("Failed to add a directory");
                    for file in 0..FILES {
                        let content = Address::zero_context_hash(absent_leaf(
                            ((top * BELOW + below) * FILES + file) as u64,
                        ));
                        let name = format!("file-{file}");
                        state
                            .node_add(
                                repository.clone(),
                                below_node,
                                file_node(&name, content),
                                &name,
                            )
                            .await
                            .expect("Failed to add a file");
                        expected.push(content);
                    }
                }
            }
            let signature = state
                .serialize(repository.clone(), &fixture.test_repository.write_token)
                .await
                .expect("Failed to serialize the state");
            let expected = sorted(expected);
            for run in 0..50 {
                let to = State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the state");
                let collected = fixture
                    .collect_revision(to, Collection::New)
                    .await
                    .expect("the tree is collected");
                assert_eq!(sorted(collected), expected, "run {run}");
            }
        })
        .await;
    }

    /// Content held durably throughout, a list of lists and its leaves: the walks asking for
    /// leaves keep nothing, and a push of a revision stored durably naming it collects nothing.
    #[tokio::test]
    async fn content_held_durably_throughout_keeps_nothing() {
        with_durable_remote_fixture(Some(QUERY_LIMIT), |fixture| async move {
            let leaves = three_sublists_of_leaves(&fixture, 0).await;
            let mut sublists = [Hash::default(); 3];
            for (index, leaves) in leaves.iter().enumerate() {
                sublists[index] = fixture
                    .durable_list_of(leaves, index as u64 * 3 * LEAF_SIZE)
                    .await
                    .hash;
            }
            let top = durable_list_of_sublists(&fixture, &sublists).await;
            let long = leaves_longer_than_a_query(&fixture, 100).await;
            let long = fixture.durable_list_of(&long, 0).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[top, long], collection).await,
                    Vec::new(),
                    "{collection:?}"
                );
                let collected = fixture
                    .collect_durable_revision(&[top, long], None, collection)
                    .await
                    .expect("a durable revision is collected");
                assert_eq!(collected, Vec::new(), "{collection:?}");
            }
        })
        .await;
    }

    /// The content of a file of one fragment, absent, held durably, or held but not durably: the
    /// walks asking for leaves keep it unless it is held durably, and a walk of every address
    /// keeps it.
    #[tokio::test]
    async fn a_content_of_one_fragment_is_kept_unless_held_durably() {
        with_durable_remote_fixture(None, |fixture| async move {
            let absent = Address::zero_context_hash(absent_leaf(0));
            let durable = Address::zero_context_hash(fixture.durable_leaf(1).await);
            let held = Address::zero_context_hash(fixture.leaf(2).await);
            for (content, kept) in [(absent, true), (durable, false), (held, true)] {
                for collection in ASKING {
                    let expected = if kept { vec![content] } else { Vec::new() };
                    assert_eq!(
                        fixture.walk(&[content], collection).await,
                        expected,
                        "{collection:?}, {content}"
                    );
                }
                assert_eq!(
                    fixture.walk(&[content], Collection::All).await,
                    vec![content]
                );
            }
        })
        .await;
    }

    /// A durable list all of whose leaves are absent has each entry described, as its first entry
    /// tells no tier: the walks asking for leaves keep exactly the leaves, and not the list.
    #[tokio::test]
    async fn a_durable_list_of_absent_leaves_keeps_exactly_its_leaves() {
        with_durable_remote_fixture(Some(QUERY_LIMIT), |fixture| async move {
            let leaves: Vec<Hash> = (0..2 * QUERY_LIMIT as u64).map(absent_leaf).collect();
            let list = fixture.durable_list_of(&leaves, 0).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[list], collection).await,
                    sorted(addresses_of(&leaves)),
                    "{collection:?}"
                );
            }
            let mut every = addresses_of(&leaves);
            every.push(list);
            assert_eq!(fixture.walk(&[list], Collection::All).await, sorted(every));
        })
        .await;
    }

    /// A list held but not durably, all of whose leaves are durable: the walks asking for leaves
    /// keep exactly the list, and none of its leaves.
    #[tokio::test]
    async fn a_list_held_not_durably_of_durable_leaves_keeps_exactly_the_list() {
        with_durable_remote_fixture(Some(QUERY_LIMIT), |fixture| async move {
            let leaves = fixture.durable_leaves(0, 2 * QUERY_LIMIT).await;
            let list = fixture.list_of(&leaves).await;
            for collection in ASKING {
                assert_eq!(
                    fixture.walk(&[list], collection).await,
                    vec![list],
                    "{collection:?}"
                );
            }
            let mut every = addresses_of(&leaves);
            every.push(list);
            assert_eq!(fixture.walk(&[list], Collection::All).await, sorted(every));
        })
        .await;
    }
}
