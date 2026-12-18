// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_base::types::Address;
use lore_base::types::CloneHeapAlloc;
use lore_base::types::Context;
use lore_base::types::ZeroHeapAlloc;
use lore_revision::branch;
use lore_revision::immutable::WriteToImmutable;
use lore_revision::lore::RepositoryId;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::NODE_NAME_LIMIT;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeBlockDataV0;
use lore_revision::node::NodeBlockDataV2;
use lore_revision::node::NodeBlockFlags;
use lore_revision::node::NodeBlockFormat;
use lore_revision::node::NodeFileMetadata;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeFlagsV2;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_storage::hash::hash_string;
use lore_storage::options::WriteOptions;
use rand::Rng;
use rand::distr::Alphanumeric;

use crate::helper::*;

#[test]
fn size() {
    assert_eq!(std::mem::size_of::<Node>(), 96, "Node size is invalid");
    assert_eq!(
        std::mem::size_of::<NodeFileMetadata>(),
        128,
        "Node file metadata size is invalid"
    );

    assert!(
        std::mem::size_of::<NodeBlock>() < lore_base::types::FRAGMENT_SIZE_THRESHOLD,
        "Node block size is invalid"
    );
    assert!(
        std::mem::size_of::<NodeFileMetadata>() < lore_base::types::FRAGMENT_SIZE_THRESHOLD,
        "Node file metadata block size is invalid"
    );
}

#[tokio::test]
async fn convert_version_v2_to_v1() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository_id = rand::random::<RepositoryId>();

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
            let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
            repository::create_local(
                path.as_path(),
                &write_token,
                repository_id,
                Context::from(uuid::Uuid::now_v7()),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("Failed to create repository");

            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store.clone(), mutable_store.clone())
                    .with_path(&path)
                    .with_id(repository_id),
            ));

            let mut block_v2 = NodeBlockDataV2::new_from_heap_zeroed();

            block_v2.flags = NodeBlockFlags::Dirty.as_u32();
            block_v2.version = NodeBlockFormat::NoTimestamp as u32;
            block_v2.node_count = 4;

            block_v2.node[0].child = 1;

            block_v2.node[1].flags = (NodeFlagsV2::File | NodeFlagsV2::StagedMergeMine).as_u32();
            block_v2.node[1].name_offset = 1;
            block_v2.node[1].name_length = 2;
            block_v2.node[1].address = rand::random::<Address>();
            block_v2.node[1].size = 123;
            block_v2.node[1].name_hash = rand::random();
            block_v2.node[1].parent = 0;
            block_v2.node[1].sibling = 2;

            block_v2.node[2].flags = NodeFlagsV2::NoFlags.as_u32();
            block_v2.node[2].name_offset = 2;
            block_v2.node[2].name_length = 3;
            block_v2.node[2].address = rand::random::<Address>();
            block_v2.node[2].size = 234;
            block_v2.node[2].name_hash = rand::random();
            block_v2.node[2].parent = 0;
            block_v2.node[2].sibling = 0;
            block_v2.node[2].child = 3;

            block_v2.node[3].flags = (NodeFlagsV2::File | NodeFlagsV2::Executable).as_u32();
            block_v2.node[3].name_offset = 3;
            block_v2.node[3].name_length = 4;
            block_v2.node[3].address = rand::random::<Address>();
            block_v2.node[3].size = 345;
            block_v2.node[3].name_hash = rand::random();
            block_v2.node[3].parent = 2;
            block_v2.node[3].sibling = 0;
            block_v2.node[3].child = 0;

            let block = NodeBlock::convert_block_v2(repository.clone(), block_v2.clone_on_heap())
                .expect("Failed to convert block");

            assert_eq!(block.node[0].child, 1, "Conversion failure");

            assert_eq!(
                block.node[1].flags as u32,
                (NodeFlags::File | NodeFlags::StagedMergeMine).as_u32(),
                "Conversion failure"
            );

            assert_eq!(block.node[2].flags as u32, 0, "Conversion failure");

            assert_eq!(block.node[2].flags as u32, 0, "Conversion failure");

            for i in 1..3 {
                assert_eq!(
                    block.node[i].child, block_v2.node[i].child,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].name_offset, block_v2.node[i].name_offset,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].name_length, block_v2.node[i].name_length,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].address, block_v2.node[i].address,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].size, block_v2.node[i].size,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].name_hash, block_v2.node[i].name_hash,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].parent, block_v2.node[i].parent,
                    "Conversion failure"
                );
                assert_eq!(
                    block.node[i].sibling, block_v2.node[i].sibling,
                    "Conversion failure"
                );
            }
        }))
        .await
        .expect("Test task failed");
}

#[tokio::test]
async fn add_delete() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let block = NodeBlock::new_zeroed();

            let mut rng = rand::rng();
            for pass in 0..1000 {
                let to_add = rng.random_range(1..BLOCK_NODE_COUNT);
                for _ in 0..to_add {
                    let mut block_writer = block.write_for_tests();
                    let node_index = block_writer.grab_node_unused(0);
                    if node_index == INVALID_NODE {
                        continue;
                    }
                    let (name_offset, name_length) = {
                        let node = block_writer.node(node_index as usize);
                        (node.name_offset, node.name_length)
                    };
                    let random_string: String = rand::rng()
                        .sample_iter(&Alphanumeric)
                        .take(rng.random_range(1..16))
                        .map(char::from)
                        .collect();
                    let name = format!("{node_index}_{pass}_{random_string}");
                    let (name_offset, name_length) = block_writer
                        .node_name_store(name.as_str(), name_offset, name_length)
                        .expect("node_name_store should succeed in test");

                    let node = block_writer.node(node_index as usize);
                    node.name_offset = name_offset;
                    node.name_length = name_length;
                }

                let mut to_delete = rng.random_range(0..block.read().node_count());
                to_delete = to_delete.saturating_sub(1);
                if to_delete > 0 {
                    for _ in 0..to_delete {
                        let mut block_writer = block.write_for_tests();
                        let node_index = rng.random_range(0..block_writer.node_count());
                        let node = block_writer.node(node_index);
                        if node.flags & NodeFlags::Discarded != 0 {
                            continue;
                        }
                        block_writer.discard_node(0, node_index);
                    }
                }
                block.node_name_repack();

                // Loop all nodes and ensure they are correctly named
                let node_count = block.read().node_count();
                if node_count > 0 {
                    for node_index in 0..node_count {
                        if block.node(node_index).flags & NodeFlags::Discarded != 0 {
                            continue;
                        }
                        let node_name = block
                            .node_name_ref(NodeBlock::node_id(0, node_index))
                            .expect("Invalid node name");
                        let (indexstr, _) = node_name
                            .split_once('_')
                            .expect("Node name had unexpected format");
                        assert_eq!(indexstr, format!("{node_index}").as_str());
                    }
                }
            }
        }))
        .await
        .expect("Test task failed");
}

/// The slots in use `nodes_in_use` gives are those `is_node_in_use` tells of
/// each slot, for node counts at and around the bitmap's word boundaries, with an unused chain
/// that crosses words.
#[test]
fn nodes_in_use_matches_each_slot_across_words() {
    for count in [0, 1, 63, 64, 65, BLOCK_NODE_COUNT] {
        let block = NodeBlock::new_zeroed();
        for _ in 0..count {
            block.write_for_tests().grab_node_unused(0);
        }
        let mut discarded = [1, 63, 64, count / 2, count.saturating_sub(1)]
            .into_iter()
            .filter(|&index| index < count)
            .collect::<Vec<_>>();
        discarded.sort_unstable();
        discarded.dedup();
        for &index in &discarded {
            block.write_for_tests().discard_node(0, index);
        }
        let reader = block.read();
        let in_use = reader.nodes_in_use();
        for slot in 0..BLOCK_NODE_COUNT {
            assert_eq!(
                in_use[slot / 64] & (1 << (slot % 64)) != 0,
                reader.is_node_in_use(slot),
                "slot {slot} of {count}"
            );
        }
        assert_eq!(
            in_use
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum::<usize>(),
            count - discarded.len(),
            "{count} nodes"
        );
    }
}

/// Each slot's answer from `nodes_in_use` and from `is_node_in_use` for `block`, a bit per slot
/// for each.
fn in_use_both_ways(block: &NodeBlock) -> ([u64; BLOCK_NODE_COUNT / 64], [bool; BLOCK_NODE_COUNT]) {
    let reader = block.read();
    (
        reader.nodes_in_use(),
        std::array::from_fn(|slot| reader.is_node_in_use(slot)),
    )
}

/// A free list whose links cycle inside the block, under a stored count far above the slots of a
/// block, is walked for at most `BLOCK_NODE_COUNT` steps, and `nodes_in_use` and
/// `is_node_in_use` both mark exactly the slots on the cycle free.
#[test]
fn a_cycling_free_list_walk_is_bounded_by_the_slots_of_a_block() {
    let block = NodeBlock::new_zeroed();
    {
        let mut writer = block.write_for_tests();
        let data = writer.node_block();
        data.node_count = 6;
        data.node_unused = 1;
        data.node_unused_count = u32::MAX;
        data.node[1].sibling = 2;
        data.node[2].sibling = 4;
        data.node[4].sibling = 2;
    }
    let reader = block.read();
    assert_eq!(reader.node_block().free_list().nth(BLOCK_NODE_COUNT), None);
    let mut on_list = reader.node_block().free_list().collect::<Vec<_>>();
    on_list.sort_unstable();
    on_list.dedup();
    assert_eq!(on_list, [1, 2, 4]);
    drop(reader);
    let (in_use, each) = in_use_both_ways(&block);
    let mut expected = [0u64; BLOCK_NODE_COUNT / 64];
    expected[0] = 0b10_1001;
    assert_eq!(in_use, expected);
    for (slot, &used) in each.iter().enumerate() {
        assert_eq!(
            used,
            in_use[slot / 64] & (1 << (slot % 64)) != 0,
            "slot {slot}"
        );
    }
}

/// A free list under a stored count larger than the list answers as under its true count,
/// whether the list ends at `INVALID_NODE`, as a discard leaves it, or, malformed, at a link that
/// leaves the block.
#[test]
fn a_free_list_under_a_stored_count_above_its_length_answers_as_under_its_true_count() {
    for leaves in [false, true] {
        let block = NodeBlock::new_zeroed();
        for _ in 0..100 {
            block.write_for_tests().grab_node_unused(1);
        }
        for index in [3, 64, 70, 99] {
            block.write_for_tests().discard_node(1, index);
        }
        if leaves {
            let mut writer = block.write_for_tests();
            let data = writer.node_block();
            let last = data.free_list().last().expect("a free slot");
            data.node[last].sibling = NodeBlock::node_id(1, 5);
        }
        let true_count = in_use_both_ways(&block);
        let on_list = block.read().node_block().free_list().collect::<Vec<_>>();
        assert_eq!(on_list, [99, 70, 64, 3], "leaves {leaves}");
        block.write_for_tests().node_block().node_unused_count = u32::MAX;
        assert_eq!(in_use_both_ways(&block), true_count, "leaves {leaves}");
        assert_eq!(
            block.read().node_block().free_list().collect::<Vec<_>>(),
            on_list,
            "leaves {leaves}"
        );
    }
}

/// A block of three named slots in block 1, `live`, `freed` and `after`, with `freed` on the free
/// list and a repack of its name table asked for.
fn block_to_repack() -> (Arc<NodeBlock>, [usize; 3]) {
    let block = NodeBlock::new_zeroed();
    let mut indices = [0; 3];
    {
        let mut writer = block.write_for_tests();
        for (at, name) in ["live", "freed", "after"].into_iter().enumerate() {
            let index = Node::index(writer.grab_node_unused(1));
            let (offset, length) = writer.node_name_store(name, 0, 0).expect("the name stores");
            let node = writer.node(index);
            node.flags = NodeFlags::File.bits();
            node.name_offset = offset;
            node.name_length = length;
            indices[at] = index;
        }
        writer.discard_node(1, indices[1]);
        writer.node_block().flags |= NodeBlockFlags::RepackNametable.bits();
    }
    (block, indices)
}

/// A block whose stored node and unused counts exceed the slots of a block repacks its name table
/// as its well-formed twin does, without indexing past the slots: whether its free list ends at
/// `INVALID_NODE` or at a link to a slot past the block's slots but below the stored node count.
#[test]
fn a_repack_under_stored_counts_past_the_slots_of_a_block_repacks_as_under_its_true_counts() {
    let (well_formed, indices) = block_to_repack();
    well_formed.write_for_tests().node_name_repack();
    let table = well_formed.read().clone_name_table();
    assert_eq!(&table[..], &b"liveafter"[..]);
    for links_past_the_slots in [false, true] {
        let (block, _) = block_to_repack();
        {
            let mut writer = block.write_for_tests();
            let data = writer.node_block();
            data.node_count = (BLOCK_NODE_COUNT + 100) as u32;
            data.node_unused_count = u32::MAX;
            if links_past_the_slots {
                data.node[indices[1]].sibling = (BLOCK_NODE_COUNT + 50) as u32;
            }
            writer.node_name_repack();
        }
        assert_eq!(
            block.read().clone_name_table(),
            table,
            "links past the slots {links_past_the_slots}"
        );
        for (at, name) in [(0, "live"), (2, "after")] {
            assert_eq!(
                block
                    .node_name_clone(NodeBlock::node_id(1, indices[at]))
                    .expect("the name reads"),
                name,
                "links past the slots {links_past_the_slots}"
            );
        }
    }
}

/// Helper to set an inline name on a `NodeV0`.
fn v0_set_inline_name(node: &mut lore_revision::node::NodeV0, name: &str) {
    assert!(
        name.len() <= NODE_NAME_LIMIT,
        "Name too long for inline V0 storage"
    );
    node.name_string[..name.len()].copy_from_slice(name.as_bytes());
    node.name_string[NODE_NAME_LIMIT] = name.len() as u8;
    node.name_hash = hash_string(name);
}

#[tokio::test]
async fn roundtrip_serialize_node_block_data_v0() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository_id = rand::random::<RepositoryId>();

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
            let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
            repository::create_local(
                path.as_path(),
                &write_token,
                repository_id,
                Context::from(uuid::Uuid::now_v7()),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("Failed to create repository");

            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store.clone(), mutable_store.clone())
                    .with_path(path)
                    .with_id(repository_id),
            ));

            let mut block_v0 = NodeBlockDataV0::new_from_heap_zeroed();
            block_v0.node_count = 4;

            // Node 0: root directory with child pointing to node 1
            block_v0.node[0].child_mtime_node = 1;
            v0_set_inline_name(&mut block_v0.node[0], "root");

            // Node 1: file node
            block_v0.node[1].flags = NodeFlags::File.bits();
            block_v0.node[1].parent = 0;
            block_v0.node[1].sibling = 2;
            block_v0.node[1].size = 1024;
            block_v0.node[1].address = rand::random::<Address>();
            v0_set_inline_name(&mut block_v0.node[1], "hello.txt");

            // Node 2: subdirectory with a child
            block_v0.node[2].parent = 0;
            block_v0.node[2].sibling = 0;
            block_v0.node[2].child_mtime_node = 3;
            block_v0.node[2].size = 0;
            block_v0.node[2].address = rand::random::<Address>();
            v0_set_inline_name(&mut block_v0.node[2], "subdir");

            // Node 3: file inside subdirectory
            block_v0.node[3].flags = NodeFlags::File.bits();
            block_v0.node[3].parent = 2;
            block_v0.node[3].sibling = 0;
            block_v0.node[3].size = 2048;
            block_v0.node[3].address = rand::random::<Address>();
            v0_set_inline_name(&mut block_v0.node[3], "nested_file.rs");

            // Serialize V0 block to the immutable store
            let address = block_v0
                .write_to_immutable(
                    repository.clone(),
                    Context::default(),
                    WriteOptions::default(),
                )
                .await
                .expect("Failed to write V0 block to immutable store");

            // Deserialize it back via NodeBlock::deserialize which should detect V0 and convert
            let state = State::new();
            let deserialized = NodeBlock::deserialize(repository.clone(), &state, address)
                .await
                .expect("Failed to deserialize V0 block");

            // Verify node count
            assert_eq!(deserialized.read().node_count(), 4);

            // Verify node 0 (root directory)
            let node0 = deserialized.node(0);
            assert_eq!(node0.child, 1);

            // Verify node 1 (file)
            let node1 = deserialized.node(1);
            assert_eq!(node1.flags & NodeFlags::File, NodeFlags::File.bits());
            assert_eq!(node1.parent, 0);
            assert_eq!(node1.sibling, 2);
            assert_eq!(node1.size, 1024);
            assert_eq!(node1.address, block_v0.node[1].address);
            let name1 = deserialized
                .node_name_clone(1)
                .expect("Failed to get node 1 name");
            assert_eq!(name1, "hello.txt");

            // Verify node 2 (subdirectory)
            let node2 = deserialized.node(2);
            assert_eq!(node2.flags & NodeFlags::File, 0);
            assert_eq!(node2.child, 3);
            assert_eq!(node2.parent, 0);
            assert_eq!(node2.sibling, 0);
            assert_eq!(node2.address, block_v0.node[2].address);
            let name2 = deserialized
                .node_name_clone(2)
                .expect("Failed to get node 2 name");
            assert_eq!(name2, "subdir");

            // Verify node 3 (nested file)
            let node3 = deserialized.node(3);
            assert_eq!(node3.flags & NodeFlags::File, NodeFlags::File.bits());
            assert_eq!(node3.parent, 2);
            assert_eq!(node3.size, 2048);
            assert_eq!(node3.address, block_v0.node[3].address);
            let name3 = deserialized
                .node_name_clone(3)
                .expect("Failed to get node 3 name");
            assert_eq!(name3, "nested_file.rs");

            // Verify the deserialized block has V1 (Nametable) format
            let reader = deserialized.read();
            assert_eq!(
                reader.node_block().version,
                NodeBlockFormat::Nametable as u32
            );
            // Dirty flag should be cleared after deserialization
            assert_eq!(
                reader.node_block().flags & NodeBlockFlags::Dirty.as_u32(),
                0
            );
            // The conversion leaves the names in memory with nothing stored
            // to load them from, which is what `State::serialize` relies on:
            // it sees a deserialized name table, writes it out as its own
            // object and records the hash here. That is where a v0 block's
            // inline names move to the current model - and only if the block
            // is edited, since serialize walks the dirty blocks. An
            // untouched v0 block stays v0 in the store and is converted
            // again on every load.
            assert!(
                deserialized.is_nametable_deserialized(),
                "the converted block must carry its name table in memory"
            );
            assert!(
                reader.node_block().name_table.is_zero(),
                "a converted block has no stored name table until it is serialized"
            );
        }))
        .await
        .expect("Test task failed");
}

/// A v0 record whose inline name length runs past the 43 bytes its name holds is refused,
/// never read past the name.
#[tokio::test]
async fn a_v0_inline_name_longer_than_its_record_is_refused() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository = Arc::new(RepositoryContext::new(default_repository_creation_args(
                immutable_store,
                mutable_store,
            )));
            let state = State::new();
            let mut refused = Vec::new();
            for length in [NODE_NAME_LIMIT + 1, 100] {
                let mut block_v0 = NodeBlockDataV0::new_from_heap_zeroed();
                block_v0.node_count = 2;
                block_v0.node[1].flags = NodeFlags::File.bits();
                block_v0.node[1].name_string[NODE_NAME_LIMIT] = length as u8;
                let converted =
                    NodeBlock::convert_block_v0(repository.clone(), &state, block_v0).await;
                refused.push(converted.is_err_and(|error| error.is_internal()));
            }
            assert_eq!(
                refused,
                [true, true],
                "inline name lengths of 44 and 100 are refused"
            );
        }))
        .await
        .expect("Test task failed");
}

/// Names no writer may store. `node_name_store` is the enforcement point, so
/// none of these can reach a name table through the API at all. A name ending
/// in a dot, a space or a colon, a drive and a stream type are refused on every
/// platform: on Windows they name another file, the directory holding them, or
/// a place outside the working tree.
const PATH_TRAVERSAL_NAMES: [&str; 24] = [
    "..",
    ".",
    "...",
    " ",
    ". .",
    ".. ",
    "../something",
    "..\\something",
    "/etc/passwd",
    "\0malicious",
    "foo\\bar",
    "a/b",
    "a/",
    "a/\\..",
    "C:",
    "c:..",
    "C:x",
    "file:",
    "file.",
    "name ",
    "file: .",
    "file::$DATA",
    "dir:$I30:$INDEX_ALLOCATION",
    ".lore::$INDEX_ALLOCATION",
];

#[test]
fn node_name_store_rejects_path_traversal() {
    for name in &PATH_TRAVERSAL_NAMES {
        let block = NodeBlock::new_zeroed();
        let err = block
            .write_for_tests()
            .node_name_store(name, 0, 0)
            .expect_err("node_name_store should reject name");
        assert!(
            err.is_invalid_arguments(),
            "expected invalid arguments for {name:?}, got: {err:?}"
        );
    }
}

#[test]
fn node_name_read_rejects_path_traversal_planted_in_the_name_table() {
    use lore_base::allocator::HeapBuf;
    use lore_revision::node::NodeBlockData;

    // A name table can arrive from a fragment written before the store-side
    // check existed, so the read path validates independently of it.
    for name in &PATH_TRAVERSAL_NAMES {
        let mut data = NodeBlockData::new_from_heap_zeroed();
        data.node_count = 1;
        data.node[0].name_offset = 0;
        data.node[0].name_length = name.len() as u32;
        let block = NodeBlock::new_with_name(data, HeapBuf::from_slice(name.as_bytes()));

        assert!(
            block.node_name_clone(0).is_err(),
            "node_name_clone should reject name: {name:?}"
        );
        assert!(
            block.node_name_ref(0).is_err(),
            "node_name_ref should reject name: {name:?}"
        );
        assert!(
            block.node_and_name_ref(0).1.is_err(),
            "node_and_name_ref should reject name: {name:?}"
        );
    }
}

#[test]
fn node_name_accepts_valid_names() {
    let valid_names = [
        "valid_file.txt",
        ".hidden",
        "a",
        "a.b",
        "hello world",
        "notes:draft",
        "12:00.log",
        "File::Spec.3pm",
    ];

    for name in &valid_names {
        let block = NodeBlock::new_zeroed();
        let node_index = {
            let mut writer = block.write_for_tests();
            let idx = writer.grab_node_unused(0) as usize;
            let (offset, length) = writer
                .node_name_store(name, 0, 0)
                .expect("node_name_store should succeed in test");
            let node = writer.node(idx);
            node.name_offset = offset;
            node.name_length = length;
            idx
        };
        let cloned = block
            .node_name_clone(NodeBlock::node_id(0, node_index))
            .unwrap_or_else(|_| panic!("node_name_clone should accept name: {name:?}"));
        assert_eq!(cloned, *name);

        let locked = block
            .node_name_ref(NodeBlock::node_id(0, node_index))
            .unwrap_or_else(|_| panic!("node_name_ref should accept name: {name:?}"));
        assert_eq!(&*locked, *name);
        drop(locked);

        let (node, locked) = block.node_and_name_ref(NodeBlock::node_id(0, node_index));
        let locked =
            locked.unwrap_or_else(|_| panic!("node_and_name_ref should accept name: {name:?}"));
        assert_eq!(&*locked, *name);
        assert_eq!(
            zerocopy::IntoBytes::as_bytes(&node),
            zerocopy::IntoBytes::as_bytes(&block.node(node_index)),
            "the node the name is read for"
        );
    }
}

#[test]
fn node_name_rejects_out_of_bounds() {
    let block = NodeBlock::new_zeroed();
    let node_index = {
        let mut writer = block.write_for_tests();
        let idx = writer.grab_node_unused(0) as usize;
        let node = writer.node(idx);
        node.name_offset = 9999;
        node.name_length = 100;
        idx
    };
    assert!(
        block
            .node_name_clone(NodeBlock::node_id(0, node_index))
            .is_err(),
        "node_name_clone should reject out-of-bounds name"
    );
    assert!(
        block
            .node_name_ref(NodeBlock::node_id(0, node_index))
            .is_err(),
        "node_name_ref should reject out-of-bounds name"
    );
    assert!(
        block
            .node_and_name_ref(NodeBlock::node_id(0, node_index))
            .1
            .is_err(),
        "node_and_name_ref should reject out-of-bounds name"
    );
}

#[tokio::test]
async fn roundtrip_serialize_node_block_data_v2() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository_id = rand::random::<RepositoryId>();

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
            let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
            repository::create_local(
                path.as_path(),
                &write_token,
                repository_id,
                Context::from(uuid::Uuid::now_v7()),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("Failed to create repository");

            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store.clone(), mutable_store.clone())
                    .with_path(&path)
                    .with_id(repository_id),
            ));

            let mut block_v2 = NodeBlockDataV2::new_from_heap_zeroed();
            block_v2.flags = NodeBlockFlags::Dirty.as_u32();
            block_v2.version = NodeBlockFormat::NoTimestamp as u32;
            block_v2.node_count = 4;

            // Node 0: root directory
            block_v2.node[0].child = 1;
            block_v2.node[0].name_hash = hash_string("root");

            // Node 1: file with StagedMergeMine flag
            block_v2.node[1].flags = (NodeFlagsV2::File | NodeFlagsV2::StagedMergeMine).as_u32();
            block_v2.node[1].name_offset = 10;
            block_v2.node[1].name_length = 5;
            block_v2.node[1].address = rand::random::<Address>();
            block_v2.node[1].size = 512;
            block_v2.node[1].name_hash = rand::random();
            block_v2.node[1].parent = 0;
            block_v2.node[1].sibling = 2;

            // Node 2: subdirectory
            block_v2.node[2].flags = NodeFlagsV2::NoFlags.as_u32();
            block_v2.node[2].name_offset = 20;
            block_v2.node[2].name_length = 6;
            block_v2.node[2].address = rand::random::<Address>();
            block_v2.node[2].size = 0;
            block_v2.node[2].name_hash = rand::random();
            block_v2.node[2].parent = 0;
            block_v2.node[2].sibling = 0;
            block_v2.node[2].child = 3;

            // Node 3: executable file
            block_v2.node[3].flags = (NodeFlagsV2::File | NodeFlagsV2::Executable).as_u32();
            block_v2.node[3].name_offset = 30;
            block_v2.node[3].name_length = 7;
            block_v2.node[3].address = rand::random::<Address>();
            block_v2.node[3].size = 4096;
            block_v2.node[3].name_hash = rand::random();
            block_v2.node[3].parent = 2;
            block_v2.node[3].sibling = 0;
            block_v2.node[3].child = 0;

            // Serialize V2 block to the immutable store
            let address = block_v2
                .write_to_immutable(
                    repository.clone(),
                    Context::default(),
                    WriteOptions::default(),
                )
                .await
                .expect("Failed to write V2 block to immutable store");

            // Deserialize it back via NodeBlock::deserialize which should detect V2 and convert
            let state = State::new();
            let deserialized = NodeBlock::deserialize(repository.clone(), &state, address)
                .await
                .expect("Failed to deserialize V2 block");

            // Verify node count
            assert_eq!(deserialized.read().node_count(), 4);

            // Verify node 0 (root directory)
            let node0 = deserialized.node(0);
            assert_eq!(node0.child, 1);

            // Verify node 1 (file with staged flags)
            let node1 = deserialized.node(1);
            assert_eq!(
                node1.flags & NodeFlags::File,
                NodeFlags::File.bits(),
                "File flag not preserved"
            );
            assert_eq!(
                node1.flags as u32,
                (NodeFlags::File | NodeFlags::StagedMergeMine).as_u32(),
                "StagedMergeMine flag not converted correctly"
            );
            assert_eq!(node1.parent, block_v2.node[1].parent);
            assert_eq!(node1.sibling, block_v2.node[1].sibling);
            assert_eq!(node1.size, block_v2.node[1].size);
            assert_eq!(node1.address, block_v2.node[1].address);
            assert_eq!(node1.name_offset, block_v2.node[1].name_offset);
            assert_eq!(node1.name_length, block_v2.node[1].name_length);
            assert_eq!(node1.name_hash, block_v2.node[1].name_hash);

            // Verify node 2 (directory, no flags)
            let node2 = deserialized.node(2);
            assert_eq!(node2.flags as u32, 0, "Directory should have no flags");
            assert_eq!(node2.child, 3);
            assert_eq!(node2.parent, block_v2.node[2].parent);
            assert_eq!(node2.sibling, block_v2.node[2].sibling);
            assert_eq!(node2.address, block_v2.node[2].address);

            // Verify node 3 (executable file)
            let node3 = deserialized.node(3);
            assert_eq!(
                node3.flags & NodeFlags::File,
                NodeFlags::File.bits(),
                "File flag not preserved on executable node"
            );
            // Executable flag is stored in mode field after V2->V1 conversion
            assert_eq!(node3.mode & 0b1, 1, "Executable bit not set in mode");
            assert_eq!(node3.parent, block_v2.node[3].parent);
            assert_eq!(node3.size, block_v2.node[3].size);
            assert_eq!(node3.address, block_v2.node[3].address);

            // Verify the deserialized block has V1 (Nametable) format
            let reader = deserialized.read();
            assert_eq!(
                reader.node_block().version,
                NodeBlockFormat::Nametable as u32
            );
            // Dirty flag should be cleared after deserialization
            assert_eq!(
                reader.node_block().flags & NodeBlockFlags::Dirty.as_u32(),
                0
            );
        }))
        .await
        .expect("Test task failed");
}

// ------------------------------------------------------------------
// Node name store size-bound enforcement
// ------------------------------------------------------------------

#[test]
fn node_name_store_accepts_small_names() {
    use lore_revision::node::NODE_NAME_MAX_SIZE;

    const _: () = assert!(
        NODE_NAME_MAX_SIZE >= 4 * 1024 * 1024,
        "NODE_NAME_MAX_SIZE must be at least 4 MiB"
    );
    let block = NodeBlock::new_zeroed();
    let (_, _) = block
        .write_for_tests()
        .node_name_store("a-file.txt", 0, 0)
        .expect("small name should succeed");
}

#[test]
fn node_name_store_rejects_when_cap_exceeded() {
    use lore_revision::node::MAX_NODE_NAME_LEN;
    use lore_revision::node::NODE_NAME_MAX_SIZE;

    let block = NodeBlock::new_zeroed();
    let mut writer = block.write_for_tests();
    // Fill the buffer with the longest name a single node may carry, until
    // one more of them would cross NODE_NAME_MAX_SIZE.
    let chunk = "A".repeat(MAX_NODE_NAME_LEN);
    let mut total = 0usize;
    while total + chunk.len() <= NODE_NAME_MAX_SIZE {
        let (_, _) = writer
            .node_name_store(chunk.as_str(), 0, 0)
            .expect("fill-up should succeed up to the cap");
        total += chunk.len();
    }
    let err = writer
        .node_name_store(chunk.as_str(), 0, 0)
        .expect_err("node_name_store should reject appends that exceed NODE_NAME_MAX_SIZE");
    assert!(err.is_oversized(), "expected oversize error, got: {err:?}");
}

#[test]
fn node_name_store_rejects_a_name_over_the_length_bound() {
    use lore_revision::node::MAX_NODE_NAME_LEN;

    let block = NodeBlock::new_zeroed();
    let mut writer = block.write_for_tests();
    // The bound itself is storable; one byte past it is not.
    let (_, length) = writer
        .node_name_store("a".repeat(MAX_NODE_NAME_LEN).as_str(), 0, 0)
        .expect("a name at the length bound must be storable");
    assert_eq!(length as usize, MAX_NODE_NAME_LEN);

    let err = writer
        .node_name_store("a".repeat(MAX_NODE_NAME_LEN + 1).as_str(), 0, 0)
        .expect_err("a name past the length bound must be rejected");
    assert!(err.is_oversized(), "expected oversize error, got: {err:?}");
}

#[test]
fn node_name_store_validates_a_reused_slot() {
    let block = NodeBlock::new_zeroed();
    let mut writer = block.write_for_tests();
    // A rename takes the in-place reuse path, which must validate too.
    let (offset, length) = writer
        .node_name_store("original", 0, 0)
        .expect("initial append");
    let err = writer
        .node_name_store("..", offset, length)
        .expect_err("reusing a slot must not bypass validation");
    assert!(
        err.is_invalid_arguments(),
        "expected invalid arguments, got: {err:?}"
    );
}

#[test]
fn node_name_store_slot_reuse_is_not_capped() {
    // In-place reuse takes the fast path that doesn't grow the buffer.
    // We confirm that once a slot exists and the new name fits, repeated
    // stores don't grow the buffer.
    let block = NodeBlock::new_zeroed();
    let mut writer = block.write_for_tests();
    // First append creates the slot at offset 0.
    let (offset0, length0) = writer
        .node_name_store("seed-entry", 0, 0)
        .expect("initial append");
    // Second append moves the buffer past the first slot.
    let (_offset1, _length1) = writer
        .node_name_store("follow", 0, 0)
        .expect("second append");
    // Now the first slot is strictly before buffer end, so a shorter name
    // at (offset0, length0) must be reused in place.
    let (new_offset, new_length) = writer
        .node_name_store("X", offset0, length0)
        .expect("slot reuse should succeed regardless of cap");
    assert_eq!(new_offset, offset0);
    assert_eq!(new_length, 1);
}

/// The local-content flag a dirty mark sets is stored with the node, and a later mark setting
/// other extension flags replaces it.
#[tokio::test]
async fn the_local_content_flag_survives_serialize_and_deserialize() {
    use lore_revision::node::NodeExtFlags;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::state::Ext;
    use lore_revision::state::Mark;

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let instance = test_repository_create(
                immutable_store,
                mutable_store,
                rand::random::<RepositoryId>(),
            )
            .await;
            let repository = instance.repository.clone();
            let state = State::new();
            let file = Node {
                flags: NodeFlags::File.bits(),
                name_hash: hash_string("out.o"),
                ..Default::default()
            };
            let cached = state
                .node_add(repository.clone(), ROOT_NODE, file, "out.o")
                .await
                .expect("add the file node");
            let deleted = state
                .node_add(
                    repository.clone(),
                    ROOT_NODE,
                    Node {
                        flags: NodeFlags::File.bits(),
                        name_hash: hash_string("gone.txt"),
                        ..Default::default()
                    },
                    "gone.txt",
                )
                .await
                .expect("add the second file node");
            for node in [cached, deleted] {
                state
                    .node_mark(
                        &repository,
                        node,
                        Mark::dirty(
                            NodeFlags::DirtyAdd,
                            Ext::Set(NodeExtFlags::LocalContent),
                            true,
                        ),
                    )
                    .await
                    .expect("mark with the local-content flag");
            }
            state
                .node_mark(
                    &repository,
                    deleted,
                    Mark::dirty(
                        NodeFlags::DirtyDelete,
                        Ext::Set(NodeExtFlags::NoFlags),
                        true,
                    ),
                )
                .await
                .expect("mark deleted");

            let signature = state
                .serialize(repository.clone(), &instance.write_token)
                .await
                .expect("serialize");
            let loaded = State::deserialize(repository.clone(), signature)
                .await
                .expect("deserialize");

            let node = loaded.node(repository.clone(), cached).await.expect("node");
            assert!(node.is_dirty_add());
            assert_eq!(node.ext_flags(), NodeExtFlags::LocalContent);
            let node = loaded.node(repository, deleted).await.expect("node");
            assert!(node.is_dirty_delete());
            assert_eq!(node.ext_flags(), NodeExtFlags::NoFlags);
        })
        .await;
}

#[test]
fn clearing_the_dirty_flags_clears_the_local_content_flag() {
    use lore_revision::node::NodeExtFlags;

    let mut node = Node {
        flags: (NodeFlags::File | NodeFlags::DirtyModify).bits(),
        ext_flags: NodeExtFlags::LocalContent.bits(),
        ..Default::default()
    };
    node.clear_dirty_flags();
    assert_eq!(node.ext_flags(), NodeExtFlags::NoFlags);

    node.flags = (NodeFlags::File | NodeFlags::DirtyAdd).bits();
    node.ext_flags = NodeExtFlags::LocalContent.bits();
    node.clear_all_change_flags();
    assert_eq!(node.ext_flags(), NodeExtFlags::NoFlags);
}

/// A save repacks the name table of a block that appended names and freed slots since its
/// load, and the repack drops the names of its free slots alone: a Discarded slot off the free
/// list, a detached record or a slot an attach holds between its grab and its publish, keeps
/// its name, as does a live one. Two free slots apart from each other, so the walk follows the
/// list past its head.
#[test]
fn a_save_repack_drops_only_the_names_of_free_slots() {
    let block = NodeBlock::new_zeroed();
    let names = [
        "live",
        "detached",
        "freed",
        "in-flight",
        "freed-too",
        "after",
    ];
    let mut indices = Vec::new();
    {
        let mut writer = block.write_for_tests();
        for name in names {
            let index = Node::index(writer.grab_node_unused(1));
            let (offset, length) = writer.node_name_store(name, 0, 0).expect("the name stores");
            let node = writer.node(index);
            node.flags = NodeFlags::File.bits();
            node.name_offset = offset;
            node.name_length = length;
            indices.push(index);
        }
        writer.node(indices[1]).flags |= NodeFlags::Discarded.bits();
        writer.node(indices[3]).flags = NodeFlags::Discarded.bits();
        writer.discard_node(1, indices[2]);
        writer.discard_node(1, indices[4]);
    }
    drop(block.saving_for_tests());
    let kept = [0, 1, 3, 5];
    for at in kept {
        assert_eq!(
            block
                .node_name_clone(NodeBlock::node_id(1, indices[at]))
                .expect("the name reads"),
            names[at],
            "slot {at} keeps its name"
        );
    }
    assert_eq!(
        block.read().clone_name_table().len(),
        kept.iter().map(|&at| names[at].len()).sum::<usize>(),
        "the free slots' names go"
    );
}

/// A free list whose count runs past its tail onto a live slot, as a broken list has it, ends
/// the repack's walk there: the live slot keeps its name.
#[test]
fn a_repack_stops_its_free_list_walk_at_a_slot_that_is_not_discarded() {
    let block = NodeBlock::new_zeroed();
    let names = ["live", "freed", "after"];
    let mut indices = Vec::new();
    {
        let mut writer = block.write_for_tests();
        for name in names {
            let index = Node::index(writer.grab_node_unused(1));
            let (offset, length) = writer.node_name_store(name, 0, 0).expect("the name stores");
            let node = writer.node(index);
            node.flags = NodeFlags::File.bits();
            node.name_offset = offset;
            node.name_length = length;
            indices.push(index);
        }
        writer.discard_node(1, indices[1]);
        writer.node(indices[1]).sibling = indices[2] as u32;
        writer.node_block().node_unused_count += 1;
        writer.node_name_repack();
    }
    for at in [0, 2] {
        assert_eq!(
            block
                .node_name_clone(NodeBlock::node_id(1, indices[at]))
                .expect("the name reads"),
            names[at],
            "slot {at} keeps its name"
        );
    }
    assert_eq!(
        block.read().clone_name_table().len(),
        names[0].len() + names[2].len(),
        "the free slot's name goes"
    );
}
