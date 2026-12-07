// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::allocator::HeapBuf;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::ZeroHeapAlloc;
use lore_revision::node::MAX_NODE_NAME_LEN;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeBlockData;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::validate_node_name_for_store;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::StateNodeChildrenWithNameIterator;
use lore_revision::state::allow_all_repositories;
use lore_storage::hash::hash_string;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;

/// Names no node may be stored under: none, one that resolves elsewhere, one holding a NUL, and
/// the repository's own directory.
const REFUSED_NAMES: [&str; 13] = [
    "", ".", "..", "a/b", "a\\b", "/", "\0a", "a\0b", "a\0", "C:", "a.", "a:$DATA", ".lore",
];

/// Names a node may be stored under, near the refused ones.
const ACCEPTED_NAMES: [&str; 6] = ["a", ".a", "a b", "notes:draft", "a\u{e9}", "..a"];

/// Each refused name fails the store rules as an invalid argument, and the store refuses it.
#[test]
fn the_store_rules_refuse_a_name_no_node_may_carry() {
    for name in REFUSED_NAMES {
        let err = validate_node_name_for_store(name).expect_err("the name must be refused");
        assert!(err.is_invalid_arguments(), "{name:?}: {err:?}");
        let block = NodeBlock::new_zeroed();
        assert!(
            block.write_for_tests().node_name_store(name, 0, 0).is_err(),
            "the store must refuse {name:?}"
        );
    }
}

/// Each accepted name passes the store rules.
#[test]
fn the_store_rules_accept_a_name_a_node_may_carry() {
    for name in ACCEPTED_NAMES {
        validate_node_name_for_store(name).unwrap_or_else(|err| panic!("{name:?}: {err:?}"));
    }
}

/// A name of the length bound passes, and one byte more is refused as oversized.
#[test]
fn the_store_rules_hold_a_name_to_the_length_bound() {
    validate_node_name_for_store(&"a".repeat(MAX_NODE_NAME_LEN)).expect("the bound is allowed");
    let err = validate_node_name_for_store(&"a".repeat(MAX_NODE_NAME_LEN + 1))
        .expect_err("past the bound is refused");
    assert!(err.is_oversized(), "{err:?}");
}

/// Names a name table can hold that the read path refuses as invalid: a NUL inside a name, and
/// bytes that are not UTF-8.
const REFUSED_ON_READ: [&[u8]; 4] = [b"a\0b", b"a\0", b"\xff", b"\xe9t\xe9.txt"];

/// A refused name planted in a block's name table is refused by a per-node read as an invalid
/// argument, which the skipping read answers as no name.
#[test]
fn a_planted_name_the_rules_refuse_is_invalid_on_read() {
    for name in REFUSED_ON_READ {
        let mut data = NodeBlockData::new_from_heap_zeroed();
        data.node_count = 1;
        data.node[0].name_length = name.len() as u32;
        let block = NodeBlock::new_with_name(data, HeapBuf::from_slice(name));

        let err = block
            .node_name_clone(0)
            .expect_err("the read refuses the name");
        assert!(err.is_invalid_arguments(), "{name:?}: {err:?}");
        assert!(
            matches!(block.node_name_ref_or_skip(0), Ok(None)),
            "{name:?}: the skipping read answers no name"
        );
    }
}

/// An empty name planted for the root reads as the root's name, and on any other node, in the
/// root's block or in a later one, is refused as an invalid argument, which the skipping read
/// answers as no name.
#[test]
fn the_read_path_refuses_an_empty_name_on_every_node_but_the_root() {
    let mut data = NodeBlockData::new_from_heap_zeroed();
    data.node_count = 2;
    let block = NodeBlock::new_with_name(data, HeapBuf::from_slice(b""));

    assert_eq!(
        block
            .node_name_clone(ROOT_NODE)
            .expect("the root's name reads"),
        ""
    );
    for node in [NodeBlock::node_id(0, 1), NodeBlock::node_id(1, 0)] {
        let err = block
            .node_name_clone(node)
            .expect_err("the read refuses the name");
        assert!(err.is_invalid_arguments(), "{node}: {err:?}");
        assert!(
            matches!(block.node_name_ref_or_skip(node), Ok(None)),
            "{node}: the skipping read answers no name"
        );
    }
}

/// A walk of a directory holding a node under each refused name skips it and lists the siblings.
#[tokio::test]
async fn a_walk_skips_a_node_whose_name_the_read_path_refuses() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            for name in REFUSED_ON_READ {
                let state = State::new();
                for added in ["alpha", "planted", "omega"] {
                    state
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            Node {
                                flags: NodeFlags::File.bits(),
                                name_hash: hash_string(added),
                                ..Default::default()
                            },
                            added,
                        )
                        .await
                        .expect("adding a file");
                }
                let planted = state
                    .find_subnode(repository.clone(), ROOT_NODE, hash_string("planted"))
                    .await
                    .expect("the placeholder resolves");
                state
                    .plant_node_name_for_tests(repository.clone(), planted, name)
                    .await;

                let mut walk = StateNodeChildrenWithNameIterator::new(
                    state.clone(),
                    repository.clone(),
                    ROOT_NODE,
                )
                .await
                .expect("the walk opens");
                let mut names = Vec::new();
                while let Some((_, _, listed)) = walk.next().await.expect("the walk does not fail")
                {
                    names.push(listed.to_string());
                }
                names.sort();
                assert_eq!(names, ["alpha", "omega"], "{name:?}");
            }
        })
        .await;
}
