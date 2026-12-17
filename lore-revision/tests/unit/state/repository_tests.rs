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
