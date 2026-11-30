// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore::interface::LoreGlobalArgs;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::LoreRevisionTreeAddEntry;
use lore::revision_tree::add::add;
use lore::revision_tree::call::revision_tree_call;
use lore::revision_tree::commit::LoreRevisionTreeCommitArgs;
use lore::revision_tree::commit::LoreRevisionTreeCommitOptions;
use lore::revision_tree::commit::commit;
use lore::revision_tree::delete::LoreRevisionTreeDeleteArgs;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::delete::delete;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::handle::RevisionTreeInternal;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetArgs;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetEntry;
use lore::revision_tree::metadata_set::metadata_set;
use lore::revision_tree::move_node::*;
use lore_base::error::InvalidArguments;
use lore_base::error::Oversized;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_revision::change::FileAction;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::metadata::BRANCH;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::MAX_NODE_NAME_LEN;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;

use crate::call::test_support::Recorded;
use crate::call::test_support::complete_message;
use crate::call::test_support::completes;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_tree::support::add_outcome;
use crate::revision_tree::support::added_nodes;
use crate::revision_tree::support::batch_outcomes;
use crate::revision_tree::support::children_of;
use crate::revision_tree::support::fetch_node_info;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::release;
use crate::revision_tree::support::set_mode_bits;
use crate::revision_tree::support::settle;
use crate::revision_tree::support::stored_mode;

/// Call-level id every test batch is submitted under, distinct from the
/// per-entry ids so the two cannot be confused in an assertion.
const CALL_ID: u64 = 800;

fn move_outcomes(events: &[LoreEvent]) -> Vec<(u64, NodeID, LoreErrorCode)> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeMoveComplete(data) => {
                Some((data.entry_id, data.node_id, data.error_code))
            }
            _ => None,
        })
        .collect()
}

fn file_id() -> Context {
    Context::from(uuid::Uuid::now_v7())
}

fn address(hash: u64, context: Context) -> Address {
    Address {
        hash: Hash::from_u64(hash),
        context,
    }
}

fn entry(
    entry_id: u64,
    node_id: NodeID,
    destination_parent_id: NodeID,
    dst_name: &str,
) -> LoreRevisionTreeMoveEntry {
    LoreRevisionTreeMoveEntry {
        entry_id,
        node_id,
        destination_parent_id,
        dst_name: LoreString::from_str(dst_name),
    }
}

/// Run one add batch, returning what the call reported.
async fn run_add(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeAddEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeAddArgs {
            batch_id: 1,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    (status, events)
}

/// Seed one node under `parent` and return its node id.
async fn seed(handle: LoreRevisionTree, parent: NodeID, name: &str, kind: LoreNodeType) -> NodeID {
    let (status, events) = run_add(
        handle,
        vec![LoreRevisionTreeAddEntry {
            entry_id: 1,
            parent_node_id: parent,
            parent_entry_index: 0,
            name: LoreString::from_str(name),
            kind: kind as u32,
            mode: 0o644,
            size: 10,
            address: address(1, file_id()),
        }],
    )
    .await;
    assert_eq!(status, 0, "seeding {name} must succeed");
    let (node_id, error_code) = add_outcome(&events, 1).expect("seeding must report a node id");
    assert_eq!(
        error_code,
        LoreErrorCode::None,
        "seeding {name} must report no error"
    );
    node_id
}

async fn run_move(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeMoveEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = move_node(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMoveArgs {
            batch_id: CALL_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    (status, events)
}

/// Rewrites file `node_id` to `size` bytes at content `hash`, in a call that must succeed.
async fn run_modify(handle: LoreRevisionTree, node_id: NodeID, size: u64, hash: u64) {
    use lore::revision_tree::modify::LoreRevisionTreeModifyArgs;
    use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
    use lore::revision_tree::modify::modify;

    let status = modify(
        LoreGlobalArgs::default(),
        LoreRevisionTreeModifyArgs {
            batch_id: CALL_ID,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeModifyEntry {
                entry_id: 1,
                node_id,
                mode: 0o644,
                size,
                address: address(hash, Context::default()),
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "modifying {node_id} must succeed");
}

async fn run_delete(handle: LoreRevisionTree, node_id: NodeID) {
    let status = delete(
        LoreGlobalArgs::default(),
        LoreRevisionTreeDeleteArgs {
            batch_id: 2,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeDeleteEntry {
                entry_id: 1,
                node_id,
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "deleting the fixture node must succeed");
}

/// Name the branch a commit publishes on. A handle loaded from the zero revision has
/// no parent revision to read one from and must be told.
async fn set_branch(handle: LoreRevisionTree, branch: Context) {
    let status = metadata_set(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMetadataSetArgs {
            batch_id: 3,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMetadataSetEntry {
                entry_id: 1,
                key: LoreString::from_str(BRANCH),
                value: LoreMetadata::Context(branch),
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "naming the branch must succeed");
}

async fn run_commit(handle: LoreRevisionTree, id: u64) {
    let (sink, callback) = recording_callback();
    let status = commit(
        LoreGlobalArgs::default(),
        LoreRevisionTreeCommitArgs {
            id,
            handle,
            options: LoreRevisionTreeCommitOptions::default(),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "committing must succeed, got {events:?}");
}

/// The common move: a node the loaded revision holds leaves one directory for
/// another, keeping the identity a delete-plus-add pair would have replaced.
#[tokio::test]
async fn move_reparents_a_node_and_keeps_its_file_id() {
    let partition = Partition::from([0x61u8; 16]);
    let (handle, store_handle_id) = load_handle("move-reparent", partition).await;

    let source = seed(handle, ROOT_NODE, "src", LoreNodeType::Directory).await;
    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, source, "data.bin", LoreNodeType::File).await;
    settle(handle, &[source, destination, node_id]).await;
    let before = fetch_node_info(handle, node_id).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(status, 0, "moving a node must succeed");
    assert_eq!(
        move_outcomes(&events),
        vec![(10, node_id, LoreErrorCode::None)],
        "the terminal must echo the moved node"
    );

    let after = fetch_node_info(handle, node_id).await;
    assert_eq!(
        after.parent_id, destination,
        "the node must hang off the destination"
    );
    assert_eq!(
        after.name.as_str(),
        "data.bin",
        "a move that does not rename keeps the name"
    );
    assert_eq!(
        after.file_id, before.file_id,
        "the file id must survive the move, which is what records it as a move"
    );
    assert_eq!(
        after.staged_action,
        LoreNodeStagedAction::Move as u32,
        "the node must report the move it is staged for"
    );
    assert!(
        children_of(handle, source).await.is_empty(),
        "the node must be gone from the parent it left"
    );
    assert_eq!(
        children_of(handle, destination).await,
        vec![(node_id, LoreNodeStagedAction::Move as u32)],
        "the node must be listed under the parent it arrived at"
    );
    release(handle, store_handle_id);
}

/// A child of the moved directory that is staged for deletion keeps its deletion.
/// The action bits hold one change at a time, so recording a move over it would take
/// the deletion off it and the commit would keep a node the caller removed.
#[tokio::test]
async fn move_keeps_a_child_staged_for_deletion_deleted() {
    let partition = Partition::from([0x76u8; 16]);
    let (handle, store_handle_id) = load_handle("move-deleted-child", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let directory = seed(handle, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let kept = seed(handle, directory, "kept.bin", LoreNodeType::File).await;
    let removed = seed(handle, directory, "removed.bin", LoreNodeType::File).await;
    settle(handle, &[destination, directory, kept, removed]).await;
    run_delete(handle, removed).await;

    let (status, _events) = run_move(handle, vec![entry(10, directory, destination, "dir")]).await;
    assert_eq!(status, 0, "moving the directory must succeed");

    assert_eq!(
        fetch_node_info(handle, removed).await.staged_action,
        LoreNodeStagedAction::Delete as u32,
        "the deletion must survive the move of the directory holding it"
    );
    assert_eq!(
        fetch_node_info(handle, kept).await.staged_action,
        LoreNodeStagedAction::Move as u32,
        "while a child that is staying is recorded as moved"
    );
    release(handle, store_handle_id);
}

/// A link is one node here: its subtree lives in the linked repository's tree, which
/// this handle does not mutate, so nothing descends into it.
#[tokio::test]
async fn move_moves_a_link_as_one_node() {
    let partition = Partition::from([0x77u8; 16]);
    let (handle, store_handle_id) = load_handle("move-link", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let link = seed(handle, ROOT_NODE, "link", LoreNodeType::Link).await;
    settle(handle, &[destination, link]).await;

    let (status, events) = run_move(handle, vec![entry(10, link, destination, "link")]).await;
    assert_eq!(status, 0, "moving a link must succeed");
    assert_eq!(
        move_outcomes(&events),
        vec![(10, link, LoreErrorCode::None)],
        "the link reports as the one node it is"
    );
    assert_eq!(
        fetch_node_info(handle, link).await.parent_id,
        destination,
        "the link must hang off the destination"
    );
    release(handle, store_handle_id);
}

/// A link addresses a revision this handle does not mutate, so it cannot take
/// children — and is refused for that rather than for not being a directory, which
/// would send a caller looking at the wrong thing.
#[tokio::test]
async fn move_rejects_a_link_destination() {
    let partition = Partition::from([0x78u8; 16]);
    let (handle, store_handle_id) = load_handle("move-link-destination", partition).await;

    let link = seed(handle, ROOT_NODE, "link", LoreNodeType::Link).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[link, node_id]).await;

    let (status, events) = run_move(handle, vec![entry(10, node_id, link, "data.bin")]).await;
    assert_ne!(status, 0, "a link destination must be refused");
    let reason = complete_message(&events);
    assert!(
        reason.contains("is a link"),
        "the link must be refused on its own terms, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// The name rules are the name table's own, applied here so a name it would refuse
/// fails before the batch moves anything rather than part-way through: a name over the
/// length bound as oversized, any other as an invalid argument.
#[tokio::test]
async fn move_rejects_a_name_the_name_table_would_refuse() {
    let partition = Partition::from([0x79u8; 16]);
    let (handle, store_handle_id) = load_handle("move-bad-name", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;

    let (status, events) = run_move(handle, vec![entry(10, node_id, destination, "")]).await;
    assert_ne!(status, 0, "an empty name must be refused");
    assert!(
        complete_message(&events).contains("must not be empty"),
        "the empty name must be refused on its own terms"
    );

    let (status, events) =
        run_move(handle, vec![entry(11, node_id, destination, "with/slash")]).await;
    assert_eq!(
        (status, move_outcomes(&events)),
        (
            InvalidArguments::FFI_CODE,
            vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)]
        ),
        "a name the name table would refuse must be refused"
    );

    let long = "n".repeat(MAX_NODE_NAME_LEN + 1);
    let (status, events) = run_move(handle, vec![entry(12, node_id, destination, &long)]).await;
    assert_eq!(
        (status, move_outcomes(&events)),
        (
            Oversized::FFI_CODE,
            vec![(12, INVALID_NODE, LoreErrorCode::Oversized)]
        ),
        "a name over the length bound must be refused as oversized"
    );
    assert!(
        complete_message(&events).contains("entry 0"),
        "the reason names the entry, got {events:?}"
    );
    assert_eq!(
        fetch_node_info(handle, node_id).await.parent_id,
        ROOT_NODE,
        "no rejection may move anything"
    );
    release(handle, store_handle_id);
}

/// Node ids are allocated sequentially and a block holds `BLOCK_NODE_COUNT` of them,
/// so a batch under 512 entries never leaves block zero: the chain walks, the name
/// store and the per-entry reads all stay inside one block's locks and one name
/// table. This is the test that crosses them.
#[tokio::test]
async fn move_moves_more_nodes_than_one_block_holds() {
    const BATCH: usize = 3 * BLOCK_NODE_COUNT;

    let partition = Partition::from([0x7au8; 16]);
    let (handle, store_handle_id) = load_handle("move-many-blocks", partition).await;

    let source = seed(handle, ROOT_NODE, "src", LoreNodeType::Directory).await;
    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let names: Vec<String> = (0..BATCH).map(|index| format!("file-{index:04}")).collect();
    let (status, events) = run_add(
        handle,
        names
            .iter()
            .enumerate()
            .map(|(index, name)| LoreRevisionTreeAddEntry {
                entry_id: index as u64 + 1,
                parent_node_id: source,
                parent_entry_index: 0,
                name: LoreString::from_str(name),
                kind: LoreNodeType::File as u32,
                mode: 0o644,
                size: 10,
                address: address(1, file_id()),
            })
            .collect(),
    )
    .await;
    assert_eq!(status, 0, "seeding the batch must succeed");
    let seeded: Vec<NodeID> = added_nodes(&events);
    assert_eq!(seeded.len(), BATCH, "every entry must have been created");
    assert!(
        seeded.iter().any(|node_id| NodeBlock::index(*node_id) > 0),
        "the fixture must reach past the first node block"
    );
    settle(handle, &seeded).await;

    // In listing order, so each entry unlinks from the head of the source chain
    // rather than walking it — the batch measures the block boundary, not the walk.
    let listed: Vec<NodeID> = children_of(handle, source)
        .await
        .into_iter()
        .map(|(node_id, _)| node_id)
        .collect();
    let (status, events) = run_move(
        handle,
        listed
            .iter()
            .enumerate()
            .map(|(index, node_id)| {
                entry(
                    index as u64 + 1,
                    *node_id,
                    destination,
                    &format!("moved-{index:04}"),
                )
            })
            .collect(),
    )
    .await;
    assert_eq!(status, 0, "moving the batch must succeed");
    assert_eq!(
        move_outcomes(&events).len(),
        BATCH,
        "every entry must report its own terminal"
    );
    assert!(
        children_of(handle, source).await.is_empty(),
        "the source must be left empty"
    );
    assert_eq!(
        children_of(handle, destination).await.len(),
        BATCH,
        "and the destination must hold every moved node"
    );
    let last = fetch_node_info(handle, listed[BATCH - 1]).await;
    assert_eq!(last.parent_id, destination, "including the last of them");
    assert_eq!(
        last.name.as_str(),
        "moved-1535",
        "renamed into a name table that had to grow past the block it started in"
    );
    release(handle, store_handle_id);
}

/// An entry can pass validation and be gone by the time the batch reaches it: the
/// plan phase reads every node, the apply phase then rewrites them, and nothing holds
/// the tree still in between. Driving the two phases separately puts that
/// interleaving under the test's control rather than a race's, which is the only way
/// to reach the apply phase's failure path now that validation catches everything the
/// arguments can get wrong.
#[tokio::test]
async fn an_entry_that_vanishes_after_validation_fails_the_batch_as_internal() {
    let partition = Partition::from([0x7bu8; 16]);
    let (handle, store_handle_id) = load_handle("move-vanishing", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;

    let (sink, callback) = recording_callback();
    let args = LoreRevisionTreeMoveArgs {
        batch_id: CALL_ID,
        handle,
        entries: LoreArray::from_vec(vec![entry(10, node_id, destination, "data.bin")]),
    };
    let status = revision_tree_call(
        LoreGlobalArgs::default(),
        callback,
        handle,
        args,
        move_node,
        |_: &LoreRevisionTreeMoveArgs| {},
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeMoveArgs| {
            let planned = plan_entries(
                &internal.state_for_tests(),
                &internal.repository_context,
                args.entries.as_slice(),
            )
            .await?;

            let block_index = NodeBlock::index(node_id);
            let block = internal
                .state_for_tests()
                .block(internal.repository_context.clone(), block_index)
                .await
                .expect("the block must be readable");
            block
                .write_for_tests()
                .discard_node(block_index, lore_revision::node::Node::index(node_id));

            let state = internal.state_for_tests();
            let permit = state.moves_permit().await.expect("the moves permit");
            let result = apply_plan(
                &args,
                &state,
                internal.repository_context.clone(),
                planned,
                &permit,
            )
            .await;
            emit_batch_complete(args.batch_id, LoreErrorCode::of(&result));
            result
        },
    )
    .await;

    assert_ne!(
        status, 0,
        "an entry whose node vanished after validation must fail the call"
    );
    let events = take_recorded(&sink);
    assert_eq!(
        move_outcomes(&events),
        vec![(10, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the entry must report the State's own code rather than land"
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(CALL_ID, LoreErrorCode::Internal)],
        "the batch terminal must carry the failure, not report success"
    );
    release(handle, store_handle_id);
}

/// The plan settles each entry against the tree the entries before it produce, and the apply
/// phase takes its walk of a directory's destination as done only while every entry before it
/// applied. Here the first entry, moving `b` out of `a`, fails after validation, its name table
/// filled meanwhile, so the second, moving `a` under `b`, which the plan passed with `b` moved
/// out, would close a loop: it walks again and is refused, and `a` stays under the root.
#[tokio::test]
async fn a_move_after_a_failed_entry_walks_its_destination_again() {
    let partition = Partition::from([0xe4u8; 16]);
    let (handle, store_handle_id) = load_handle("move-walks-after-failure", partition).await;

    let a = seed(handle, ROOT_NODE, "a", LoreNodeType::Directory).await;
    let b = seed(handle, a, "b", LoreNodeType::Directory).await;
    settle(handle, &[a, b]).await;
    let long_name = "n".repeat(1000);

    let (sink, callback) = recording_callback();
    let args = LoreRevisionTreeMoveArgs {
        batch_id: CALL_ID,
        handle,
        entries: LoreArray::from_vec(vec![
            entry(10, b, ROOT_NODE, &long_name),
            entry(11, a, b, "a"),
        ]),
    };
    let status = revision_tree_call(
        LoreGlobalArgs::default(),
        callback,
        handle,
        args,
        move_node,
        |_: &LoreRevisionTreeMoveArgs| {},
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeMoveArgs| {
            let state = internal.state_for_tests();
            let permit = state.moves_permit().await.expect("the moves permit");
            let planned = plan_entries(
                &state,
                &internal.repository_context,
                args.entries.as_slice(),
            )
            .await?;

            // Fill the name table `b`'s rename would grow, so the rename fails before it marks.
            let block = state
                .block_with_nametable(internal.repository_context.clone(), NodeBlock::index(b))
                .await
                .expect("the block must be readable");
            {
                let mut writer = block.write_for_tests();
                let filler = "f".repeat(1000);
                while writer.node_name_store(&filler, 0, 0).is_ok() {}
            }

            let result = apply_plan(
                &args,
                &state,
                internal.repository_context.clone(),
                planned,
                &permit,
            )
            .await;
            emit_batch_complete(args.batch_id, LoreErrorCode::of(&result));
            result
        },
    )
    .await;

    assert_ne!(status, 0, "both entries fail");
    let events = take_recorded(&sink);
    assert_eq!(
        move_outcomes(&events),
        vec![
            (10, INVALID_NODE, LoreErrorCode::Oversized),
            (11, INVALID_NODE, LoreErrorCode::InvalidArguments),
        ],
        "the rename finds no room, and the move under `b` is refused"
    );
    assert_eq!(
        children_of(handle, ROOT_NODE)
            .await
            .iter()
            .map(|(node, _)| *node)
            .collect::<Vec<_>>(),
        vec![a],
        "`a` stays under the root"
    );
    assert_eq!(
        children_of(handle, a)
            .await
            .iter()
            .map(|(node, _)| *node)
            .collect::<Vec<_>>(),
        vec![b],
        "and `b` under `a`"
    );
    release(handle, store_handle_id);
}

/// The C API verb that stages a change inside a directory `lore dirty move` moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StagedInside {
    Moved,
    Added,
    Modified,
    Deleted,
}

/// A change any C API verb stages inside a directory `lore dirty move` moved stages that
/// directory's whole move, as a stage inside it does: each file that moves with it alone takes a
/// staged move.
#[tokio::test]
async fn a_staged_change_inside_a_dirty_moved_directory_stages_its_whole_move() {
    use lore_revision::node::NodeExtFlags;
    use lore_revision::node::NodeFlags;
    use lore_revision::state::Ext;
    use lore_revision::state::Mark;
    use lore_revision::state::NameChange;

    for (index, inside) in [
        StagedInside::Moved,
        StagedInside::Added,
        StagedInside::Modified,
        StagedInside::Deleted,
    ]
    .into_iter()
    .enumerate()
    {
        let partition = Partition::from([0x5d + index as u8; 16]);
        let (handle, store_handle_id) = load_handle("staged-inside-dirty-moved", partition).await;
        let p = seed(handle, ROOT_NODE, "p", LoreNodeType::Directory).await;
        let f1 = seed(handle, p, "f1", LoreNodeType::File).await;
        let f2 = seed(handle, p, "f2", LoreNodeType::File).await;
        let x = seed(handle, ROOT_NODE, "x", LoreNodeType::File).await;
        set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
        run_commit(handle, 1).await;

        let internal = rt_handle::lookup(handle).expect("the handle must resolve");
        let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
        let marked = internal.clone();
        lore_base::runtime::LORE_CONTEXT
            .scope(execution, async move {
                let state = marked.state_for_tests();
                let repository = marked.repository_context.clone();
                let moved =
                    Mark::dirty(NodeFlags::DirtyMove, Ext::Set(NodeExtFlags::NoFlags), true);
                state
                    .node_move(
                        repository.clone(),
                        p,
                        ROOT_NODE,
                        NameChange::Rename("r"),
                        moved,
                    )
                    .await
                    .expect("the dirty move of p");
                for child in [f1, f2] {
                    state
                        .node_mark(&repository, child, moved)
                        .await
                        .expect("the dirty move of a child");
                }
            })
            .await;

        match inside {
            StagedInside::Moved => {
                let (status, _events) = run_move(handle, vec![entry(10, x, p, "x")]).await;
                assert_eq!(status, 0, "moving x into r must succeed");
            }
            StagedInside::Added => {
                let (status, _events) = run_add(
                    handle,
                    vec![LoreRevisionTreeAddEntry {
                        entry_id: 10,
                        parent_node_id: p,
                        parent_entry_index: 0,
                        name: LoreString::from_str("n"),
                        kind: LoreNodeType::File as u32,
                        mode: 0o644,
                        size: 10,
                        address: address(2, file_id()),
                    }],
                )
                .await;
                assert_eq!(status, 0, "adding n into r must succeed");
            }
            StagedInside::Modified => run_modify(handle, f1, 20, 9).await,
            StagedInside::Deleted => run_delete(handle, f1).await,
        }

        let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
        let flags = lore_base::runtime::LORE_CONTEXT
            .scope(execution, async move {
                let state = internal.state_for_tests();
                let mut flags = Vec::new();
                for node in [p, f1, f2] {
                    let record = state
                        .node(internal.repository_context.clone(), node)
                        .await
                        .expect("the node");
                    flags.push((record.is_staged_move(), record.is_dirty()));
                }
                flags
            })
            .await;
        assert!(
            flags[0].0,
            "{inside:?}: r takes its move staged, flags {flags:?}"
        );
        let moved_with: &[(bool, bool)] = match inside {
            StagedInside::Moved | StagedInside::Added => &flags[1..],
            StagedInside::Modified | StagedInside::Deleted => &flags[2..],
        };
        assert!(
            moved_with.iter().all(|&flags| flags == (true, false)),
            "{inside:?}: the files moved with r alone take staged moves, flags {flags:?}"
        );
        release(handle, store_handle_id);
    }
}

/// What keeping the node buys: the delta the commit writes names it under a move
/// action, so the revision graph carries its history across the change rather than
/// reading as a deletion and an unrelated addition.
#[tokio::test]
async fn a_committed_move_is_recorded_as_a_move_in_the_revision_delta() {
    let partition = Partition::from([0x75u8; 16]);
    let (handle, store_handle_id) = load_handle("move-delta", partition).await;

    let source = seed(handle, ROOT_NODE, "src", LoreNodeType::Directory).await;
    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, source, "data.bin", LoreNodeType::File).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(status, 0, "moving a committed node must succeed");
    run_commit(handle, 2).await;

    // The delta lives in the immutable store, which resolves its session from the
    // execution context a verb installs — so reading it outside one needs a scope.
    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let delta = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            internal
                .state_for_tests()
                .node_change(internal.repository_context.clone(), node_id)
                .await
        })
        .await
        .expect("the published revision must carry a delta")
        .expect("the moved node must be named in it");
    assert_eq!(
        delta.action,
        FileAction::Move as u16,
        "the delta must record a move, not a deletion and an addition"
    );
    release(handle, store_handle_id);
}

/// A moved file rewritten before the commit is recorded as a move with its new content, as the
/// working-tree staging path records an edited moved file: the history carries the move.
#[tokio::test]
async fn a_moved_file_modified_before_the_commit_is_recorded_as_a_move() {
    let partition = Partition::from([0xe6u8; 16]);
    let (handle, store_handle_id) = load_handle("move-modify-delta", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(status, 0, "moving a committed file must succeed");
    run_modify(handle, node_id, 20, 2).await;
    run_commit(handle, 2).await;

    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let delta = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            internal
                .state_for_tests()
                .node_change(internal.repository_context.clone(), node_id)
                .await
        })
        .await
        .expect("the published revision must carry a delta")
        .expect("the moved file must be named in it");
    assert_eq!(
        delta.action,
        FileAction::Move as u16,
        "the delta must record the move, not a modification"
    );
    let info = fetch_node_info(handle, node_id).await;
    assert_eq!(
        (info.parent_id, info.size, info.address.hash),
        (destination, 20, Hash::from_u64(2)),
        "the file is committed at its new place with its new content"
    );
    release(handle, store_handle_id);
}

/// A file whose move is marked dirty and not staged, as `lore file dirty move` marks it, and then
/// rewritten through the handle is staged as a move carrying the edit: the commit records the move
/// with modify set and leaves the file with no change marked.
#[tokio::test]
async fn a_dirty_moved_file_modified_before_the_commit_is_recorded_as_a_move_with_modify() {
    use lore_revision::change::Flags;
    use lore_revision::node::NodeExtFlags;
    use lore_revision::node::NodeFlags;
    use lore_revision::state::Ext;
    use lore_revision::state::Mark;
    use lore_revision::state::NameChange;

    let partition = Partition::from([0xe7u8; 16]);
    let (handle, store_handle_id) = load_handle("dirty-move-modify-delta", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let state = internal.state_for_tests();
    let repository = internal.repository_context.clone();
    lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            let own = Mark::dirty(NodeFlags::DirtyMove, Ext::Set(NodeExtFlags::NoFlags), true);
            state
                .node_move(
                    repository.clone(),
                    node_id,
                    destination,
                    NameChange::Keep,
                    own,
                )
                .await
                .expect("the dirty move");
            state
                .node_mark_destination(&repository, destination, own)
                .await
                .expect("the destination marked");
        })
        .await;

    run_modify(handle, node_id, 20, 2).await;
    run_commit(handle, 2).await;

    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let (delta, flags) = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            let state = internal.state_for_tests();
            let delta = state
                .node_change(internal.repository_context.clone(), node_id)
                .await
                .expect("the published revision must carry a delta")
                .expect("the moved file must be named in it");
            let node = state
                .node(internal.repository_context.clone(), node_id)
                .await
                .expect("the committed node");
            (delta, node.flags)
        })
        .await;
    assert_eq!(
        delta.action,
        FileAction::Move as u16,
        "the delta records the move"
    );
    assert!(
        Flags::from_bits_retain(delta.flags).contains(Flags::Modify),
        "the move carries the edit: {delta:?}"
    );
    assert_eq!(
        flags & (NodeFlags::StagedBits | NodeFlags::DirtyBits).bits(),
        0,
        "the committed file holds no change, flags {flags:#x}"
    );
    let info = fetch_node_info(handle, node_id).await;
    assert_eq!(
        (info.parent_id, info.size),
        (destination, 20),
        "the file is committed at its new place with its new content"
    );
    release(handle, store_handle_id);
}

/// Naming the node's current parent renames it where it is, which is the same
/// operation with the reparenting left out.
#[tokio::test]
async fn move_renames_a_node_where_it_is() {
    let partition = Partition::from([0x62u8; 16]);
    let (handle, store_handle_id) = load_handle("move-rename", partition).await;

    let node_id = seed(handle, ROOT_NODE, "before.bin", LoreNodeType::File).await;
    settle(handle, &[node_id]).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, ROOT_NODE, "after.bin")]).await;
    assert_eq!(status, 0, "renaming a node must succeed");

    let after = fetch_node_info(handle, node_id).await;
    assert_eq!(
        after.name.as_str(),
        "after.bin",
        "the name must be the new one"
    );
    assert_eq!(after.parent_id, ROOT_NODE, "a rename does not reparent");
    release(handle, store_handle_id);
}

/// A name differing only in case is a rename, not a node already where it is:
/// the name hash ignores case, so the stored name is what decides.
#[tokio::test]
async fn move_renames_a_node_that_only_changes_case() {
    let partition = Partition::from([0x63u8; 16]);
    let (handle, store_handle_id) = load_handle("move-case", partition).await;

    let node_id = seed(handle, ROOT_NODE, "readme.md", LoreNodeType::File).await;
    settle(handle, &[node_id]).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, ROOT_NODE, "README.md")]).await;
    assert_eq!(status, 0, "a case-only rename must succeed");
    assert_eq!(
        fetch_node_info(handle, node_id).await.name.as_str(),
        "README.md",
        "the stored name must take the new case"
    );
    release(handle, store_handle_id);
}

/// A moved directory takes its subtree with it. The children's own records do not
/// change, but their paths do, so each is recorded as moved as well.
#[tokio::test]
async fn move_records_the_whole_subtree_as_moved() {
    let partition = Partition::from([0x64u8; 16]);
    let (handle, store_handle_id) = load_handle("move-subtree", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let directory = seed(handle, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let nested = seed(handle, directory, "nested", LoreNodeType::Directory).await;
    let leaf = seed(handle, nested, "deep.bin", LoreNodeType::File).await;
    settle(handle, &[destination, directory, nested, leaf]).await;

    let (status, _events) = run_move(handle, vec![entry(10, directory, destination, "dir")]).await;
    assert_eq!(status, 0, "moving a directory must succeed");

    assert_eq!(
        fetch_node_info(handle, nested).await.staged_action,
        LoreNodeStagedAction::Move as u32,
        "a child of the moved directory must be recorded as moved"
    );
    assert_eq!(
        fetch_node_info(handle, leaf).await.staged_action,
        LoreNodeStagedAction::Move as u32,
        "the record must reach the whole subtree, not just its top"
    );
    assert_eq!(
        fetch_node_info(handle, nested).await.parent_id,
        directory,
        "the subtree travels by its parent pointers, which do not change"
    );
    release(handle, store_handle_id);
}

/// A node this handle added is in no revision a move could be recorded against,
/// so it stays staged as an addition wherever it lands.
#[tokio::test]
async fn a_node_this_handle_added_stays_an_addition_when_moved() {
    let partition = Partition::from([0x65u8; 16]);
    let (handle, store_handle_id) = load_handle("move-added", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    settle(handle, &[destination]).await;
    let node_id = seed(handle, ROOT_NODE, "fresh.bin", LoreNodeType::File).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "fresh.bin")]).await;
    assert_eq!(status, 0, "moving an added node must succeed");
    assert_eq!(
        fetch_node_info(handle, node_id).await.staged_action,
        LoreNodeStagedAction::Add as u32,
        "an addition that moves is still an addition"
    );
    release(handle, store_handle_id);
}

/// A node cannot be moved into its own subtree: the subtree would leave the tree
/// with it, reachable from nothing.
#[tokio::test]
async fn move_rejects_a_destination_inside_the_moved_subtree() {
    let partition = Partition::from([0x66u8; 16]);
    let (handle, store_handle_id) = load_handle("move-descendant", partition).await;

    let directory = seed(handle, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let nested = seed(handle, directory, "nested", LoreNodeType::Directory).await;
    settle(handle, &[directory, nested]).await;

    let (status, events) = run_move(handle, vec![entry(10, directory, nested, "dir")]).await;
    assert_ne!(
        status, 0,
        "a move into the node's own subtree must be refused"
    );
    assert_eq!(
        move_outcomes(&events),
        vec![(10, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the entry must be refused as a bad argument"
    );
    let reason = complete_message(&events);
    assert!(
        reason.contains("descendants"),
        "the loop must be refused on its own terms, got {reason:?}"
    );
    assert_eq!(
        fetch_node_info(handle, directory).await.parent_id,
        ROOT_NODE,
        "the refused move must leave the node where it was"
    );
    release(handle, store_handle_id);
}

/// Only a directory holds children, so a file cannot be a destination.
#[tokio::test]
async fn move_rejects_a_destination_that_is_not_a_directory() {
    let partition = Partition::from([0x67u8; 16]);
    let (handle, store_handle_id) = load_handle("move-file-destination", partition).await;

    let file = seed(handle, ROOT_NODE, "leaf.bin", LoreNodeType::File).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[file, node_id]).await;

    let (status, events) = run_move(handle, vec![entry(10, node_id, file, "data.bin")]).await;
    assert_ne!(status, 0, "a file destination must be refused");
    let reason = complete_message(&events);
    assert!(
        reason.contains("not a directory"),
        "the destination must be refused for its kind, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// The root is the revision itself: it has no parent to move it under.
#[tokio::test]
async fn move_rejects_the_root() {
    let partition = Partition::from([0x68u8; 16]);
    let (handle, store_handle_id) = load_handle("move-root", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    settle(handle, &[destination]).await;

    let (status, events) = run_move(handle, vec![entry(10, ROOT_NODE, destination, "root")]).await;
    assert_ne!(status, 0, "the root must not be movable");
    let reason = complete_message(&events);
    assert!(
        reason.contains("the root is the revision itself"),
        "the root must be refused on its own terms, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// Neither end of a move may name a node that is not there.
#[tokio::test]
async fn move_rejects_an_unknown_node_and_an_unknown_destination() {
    let partition = Partition::from([0x69u8; 16]);
    let (handle, store_handle_id) = load_handle("move-unknown", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;

    let (status, events) = run_move(
        handle,
        vec![entry(10, INVALID_NODE, destination, "data.bin")],
    )
    .await;
    assert_ne!(status, 0, "an unknown node must be refused");
    assert!(
        complete_message(&events).contains("node id is unknown"),
        "the node must be refused as unknown"
    );

    let (status, events) =
        run_move(handle, vec![entry(11, node_id, INVALID_NODE, "data.bin")]).await;
    assert_ne!(status, 0, "an unknown destination must be refused");
    assert!(
        complete_message(&events).contains("destination parent id is unknown"),
        "the destination must be refused as unknown"
    );
    release(handle, store_handle_id);
}

/// Two siblings cannot share a name, so a name the destination already holds is
/// refused rather than duplicated for the commit to reject later.
#[tokio::test]
async fn move_rejects_a_name_the_destination_already_holds() {
    let partition = Partition::from([0x6au8; 16]);
    let (handle, store_handle_id) = load_handle("move-collision", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let occupant = seed(handle, destination, "data.bin", LoreNodeType::File).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, occupant, node_id]).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_ne!(status, 0, "a taken name must be refused");
    let reason = complete_message(&events);
    assert!(
        reason.contains("already holds that name"),
        "the collision must be refused on its own terms, got {reason:?}"
    );
    assert_eq!(
        fetch_node_info(handle, node_id).await.parent_id,
        ROOT_NODE,
        "the refused move must leave the node where it was"
    );
    release(handle, store_handle_id);
}

/// A child staged for deletion leaves the revision at the commit that freezes the
/// tree, so the name it carries until then is not a name to collide with: the commit
/// records the child's deletion and the move.
#[tokio::test]
async fn move_takes_a_name_only_a_deleted_child_holds() {
    let partition = Partition::from([0x6bu8; 16]);
    let (handle, store_handle_id) = load_handle("move-onto-deleted", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let occupant = seed(handle, destination, "data.bin", LoreNodeType::File).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;
    run_delete(handle, occupant).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(
        status, 0,
        "a name only a node staged for deletion holds must be free"
    );
    assert_eq!(
        fetch_node_info(handle, node_id).await.parent_id,
        destination,
        "the move must have landed"
    );
    run_commit(handle, 2).await;

    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let actions = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            let state = internal.state_for_tests();
            let mut actions = Vec::new();
            for node in [occupant, node_id] {
                let change = state
                    .node_change(internal.repository_context.clone(), node)
                    .await
                    .expect("the published revision must carry a delta");
                let delta = match change {
                    Some(change) => Some(change),
                    None => state
                        .node_deletion(internal.repository_context.clone(), node)
                        .await
                        .expect("the published revision must carry a delta"),
                };
                actions.push(delta.map(|delta| delta.action));
            }
            actions
        })
        .await;
    assert_eq!(
        actions,
        [
            Some(FileAction::Delete as u16),
            Some(FileAction::Move as u16)
        ],
        "the delta must record the child's deletion and the move"
    );
    assert_eq!(
        children_of(handle, destination).await.len(),
        1,
        "the revision holds one child of the name"
    );
    release(handle, store_handle_id);
}

/// A move that would change nothing is a mistake rather than a no-op: recording it
/// would report a move the revision graph never made.
#[tokio::test]
async fn move_rejects_a_node_already_where_it_is_asked_to_go() {
    let partition = Partition::from([0x6cu8; 16]);
    let (handle, store_handle_id) = load_handle("move-noop", partition).await;

    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[node_id]).await;

    let (status, events) = run_move(handle, vec![entry(10, node_id, ROOT_NODE, "data.bin")]).await;
    assert_ne!(status, 0, "a move that changes nothing must be refused");
    let reason = complete_message(&events);
    assert!(
        reason.contains("already under that parent by that name"),
        "the no-op must be refused on its own terms, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// Two moves that are each legal on their own and jointly a loop: the batch is
/// settled against the tree it produces, so it is the second entry that is refused.
#[tokio::test]
async fn move_rejects_a_batch_whose_entries_form_a_loop() {
    let partition = Partition::from([0x6du8; 16]);
    let (handle, store_handle_id) = load_handle("move-batch-loop", partition).await;

    let first = seed(handle, ROOT_NODE, "a", LoreNodeType::Directory).await;
    let second = seed(handle, ROOT_NODE, "b", LoreNodeType::Directory).await;
    settle(handle, &[first, second]).await;

    let (status, events) = run_move(
        handle,
        vec![entry(10, first, second, "a"), entry(11, second, first, "b")],
    )
    .await;
    assert_ne!(status, 0, "a batch that closes a loop must be refused");
    assert_eq!(
        move_outcomes(&events),
        vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the entry that closes the loop is the one refused"
    );
    assert_eq!(
        fetch_node_info(handle, first).await.parent_id,
        ROOT_NODE,
        "a refused batch leaves every node where it was, including the entry that \
             passed its own checks"
    );
    release(handle, store_handle_id);
}

/// Two nodes exchange directories in one call. Neither entry could run alone —
/// each wants a name the other still holds — so the names are settled against the
/// tree the batch produces.
#[tokio::test]
async fn move_swaps_two_nodes_between_directories() {
    let partition = Partition::from([0x6eu8; 16]);
    let (handle, store_handle_id) = load_handle("move-swap", partition).await;

    let first = seed(handle, ROOT_NODE, "a", LoreNodeType::Directory).await;
    let second = seed(handle, ROOT_NODE, "b", LoreNodeType::Directory).await;
    let from_first = seed(handle, first, "x.bin", LoreNodeType::File).await;
    let from_second = seed(handle, second, "x.bin", LoreNodeType::File).await;
    settle(handle, &[first, second, from_first, from_second]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, from_first, second, "x.bin"),
            entry(11, from_second, first, "x.bin"),
        ],
    )
    .await;
    assert_eq!(status, 0, "a swap must succeed");
    assert_eq!(
        move_outcomes(&events),
        vec![
            (10, from_first, LoreErrorCode::None),
            (11, from_second, LoreErrorCode::None),
        ],
        "both entries must report their own node"
    );
    assert_eq!(
        children_of(handle, first).await,
        vec![(from_second, LoreNodeStagedAction::Move as u32)],
        "the second node must have taken the first's place"
    );
    assert_eq!(
        children_of(handle, second).await,
        vec![(from_first, LoreNodeStagedAction::Move as u32)],
        "and the first the second's"
    );
    release(handle, store_handle_id);
}

/// A name the batch vacates is free, but a name two entries both want is not: they
/// would leave one directory holding two children under one name.
#[tokio::test]
async fn move_rejects_two_entries_taking_one_name() {
    let partition = Partition::from([0x6fu8; 16]);
    let (handle, store_handle_id) = load_handle("move-batch-collision", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let first = seed(handle, ROOT_NODE, "one.bin", LoreNodeType::File).await;
    let second = seed(handle, ROOT_NODE, "two.bin", LoreNodeType::File).await;
    settle(handle, &[destination, first, second]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, first, destination, "same.bin"),
            entry(11, second, destination, "same.bin"),
        ],
    )
    .await;
    assert_ne!(status, 0, "two entries taking one name must be refused");
    assert_eq!(
        move_outcomes(&events),
        vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the second claim on the name is the one refused"
    );
    assert_eq!(
        children_of(handle, destination).await,
        vec![],
        "a refused batch moves nothing"
    );
    release(handle, store_handle_id);
}

/// One node, one destination: two entries moving it leave the outcome depending on
/// which ran last, so the caller sends the destination it wants once.
#[tokio::test]
async fn move_rejects_a_repeated_node_id() {
    let partition = Partition::from([0x70u8; 16]);
    let (handle, store_handle_id) = load_handle("move-repeated-node", partition).await;

    let first = seed(handle, ROOT_NODE, "a", LoreNodeType::Directory).await;
    let second = seed(handle, ROOT_NODE, "b", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[first, second, node_id]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, node_id, first, "data.bin"),
            entry(11, node_id, second, "data.bin"),
        ],
    )
    .await;
    assert_ne!(status, 0, "moving one node twice must be refused");
    assert_eq!(
        move_outcomes(&events),
        vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the repeat is the entry refused"
    );
    release(handle, store_handle_id);
}

/// A caller id correlates one entry, so a repeat would leave two terminals a caller
/// cannot tell apart. Zero says the entry is not being correlated and may repeat.
#[tokio::test]
async fn move_rejects_a_repeated_caller_id_but_accepts_repeated_zeros() {
    let partition = Partition::from([0x71u8; 16]);
    let (handle, store_handle_id) = load_handle("move-repeated-id", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let first = seed(handle, ROOT_NODE, "one.bin", LoreNodeType::File).await;
    let second = seed(handle, ROOT_NODE, "two.bin", LoreNodeType::File).await;
    settle(handle, &[destination, first, second]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, first, destination, "one.bin"),
            entry(10, second, destination, "two.bin"),
        ],
    )
    .await;
    assert_ne!(status, 0, "a repeated caller id must be refused");
    assert!(
        complete_message(&events).contains("two entries share one caller id"),
        "the repeat must be refused on its own terms"
    );

    let (status, events) = run_move(
        handle,
        vec![
            entry(0, first, destination, "one.bin"),
            entry(0, second, destination, "two.bin"),
        ],
    )
    .await;
    assert_eq!(status, 0, "repeated zero ids must be accepted");
    assert_eq!(
        move_outcomes(&events),
        vec![
            (0, first, LoreErrorCode::None),
            (0, second, LoreErrorCode::None),
        ],
        "both entries must report under the id they were given"
    );
    release(handle, store_handle_id);
}

/// Every entry is checked before any node is touched, so one bad entry leaves the
/// whole batch unapplied — including the node the good entry named.
#[tokio::test]
async fn move_rejects_the_whole_batch_and_changes_nothing() {
    let partition = Partition::from([0x72u8; 16]);
    let (handle, store_handle_id) = load_handle("move-atomic", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;
    let before = fetch_node_info(handle, node_id).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, node_id, destination, "data.bin"),
            entry(11, INVALID_NODE, destination, "other.bin"),
        ],
    )
    .await;
    assert_ne!(status, 0, "a batch with a bad entry must be refused");
    assert_eq!(
        move_outcomes(&events),
        vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "only the offending entry reports a terminal"
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(CALL_ID, LoreErrorCode::InvalidArguments)],
        "the batch terminal must fire exactly once, carrying the call's outcome"
    );

    let after = fetch_node_info(handle, node_id).await;
    assert_eq!(
        after.parent_id, before.parent_id,
        "the node the accepted entry named must not have moved"
    );
    assert_eq!(
        after.file_id, before.file_id,
        "and must keep the identity it had"
    );
    assert_eq!(
        after.staged_action, before.staged_action,
        "a refused batch stages nothing"
    );
    release(handle, store_handle_id);
}

/// A batch with nothing in it asks for nothing and gets it, reporting only the
/// call's own terminal.
#[tokio::test]
async fn move_with_no_entries_succeeds() {
    let partition = Partition::from([0x73u8; 16]);
    let (handle, store_handle_id) = load_handle("move-empty", partition).await;

    let (status, events) = run_move(handle, vec![]).await;
    assert_eq!(status, 0, "an empty batch must succeed");
    assert!(
        move_outcomes(&events).is_empty(),
        "no entry means no per-entry terminal"
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(CALL_ID, LoreErrorCode::None)],
        "the batch terminal must still fire exactly once"
    );
    release(handle, store_handle_id);
}

/// A handle that never resolves has no entries to report against: the failure
/// belongs to the call, so only the batch terminal carries it.
#[tokio::test]
async fn move_on_unknown_handle_reports_only_the_batch_terminal() {
    let (status, events) = run_move(
        LoreRevisionTree::INVALID,
        vec![entry(10, 1, ROOT_NODE, "data.bin")],
    )
    .await;
    assert_ne!(status, 0, "an unknown handle must fail the call");
    assert!(
        move_outcomes(&events).is_empty(),
        "no entry terminal fires when the handle never resolved"
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(CALL_ID, LoreErrorCode::InvalidArguments)],
        "the batch terminal must carry the handle failure"
    );
}

/// The event contract: every entry's terminal, then exactly one batch terminal,
/// then the call's `Complete`.
#[tokio::test]
async fn move_reports_entries_then_the_batch_terminal_then_complete() {
    let partition = Partition::from([0x74u8; 16]);
    let (handle, store_handle_id) = load_handle("move-ordering", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let first = seed(handle, ROOT_NODE, "one.bin", LoreNodeType::File).await;
    let second = seed(handle, ROOT_NODE, "two.bin", LoreNodeType::File).await;
    settle(handle, &[destination, first, second]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, first, destination, "one.bin"),
            entry(11, second, destination, "two.bin"),
        ],
    )
    .await;
    assert_eq!(status, 0, "the batch must succeed");

    let order: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeMoveComplete(_) => Some("move"),
            LoreEvent::RevisionTreeBatchComplete(_) => Some("batch"),
            LoreEvent::Complete(_) => Some("complete"),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        ["move", "move", "batch", "complete"],
        "entries report in batch order, then the batch, then the call, got {events:?}"
    );
    assert_eq!(
        move_outcomes(&events),
        vec![
            (10, first, LoreErrorCode::None),
            (11, second, LoreErrorCode::None)
        ],
        "entries report in batch order"
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(CALL_ID, LoreErrorCode::None)]
    );
    let completes = completes(&events);
    assert_eq!(completes.len(), 1, "exactly one Complete event");
    assert_eq!(completes[0].status, 0);
    assert!(completes[0].error.message.is_empty());
    release(handle, store_handle_id);
}

/// A node staged for deletion is already on its way out of the revision, so moving it
/// would record a path change for a node the next commit drops.
#[tokio::test]
async fn move_rejects_a_node_staged_for_deletion() {
    let partition = Partition::from([0x7cu8; 16]);
    let (handle, store_handle_id) = load_handle("move-deleted-node", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;
    run_delete(handle, node_id).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_ne!(status, 0, "a node staged for deletion must not be movable");
    let reason = complete_message(&events);
    assert!(
        reason.contains("staged for deletion"),
        "the deletion must be the reason given, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// A destination staged for deletion takes whatever is moved under it when the commit
/// drops it — the same rule `add` applies to a parent.
#[tokio::test]
async fn move_rejects_a_destination_staged_for_deletion() {
    let partition = Partition::from([0x7du8; 16]);
    let (handle, store_handle_id) = load_handle("move-deleted-destination", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;
    run_delete(handle, destination).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_ne!(
        status, 0,
        "a destination staged for deletion must be refused"
    );
    let reason = complete_message(&events);
    assert!(
        reason.contains("would go with it"),
        "the destination must be refused for where it is heading, got {reason:?}"
    );
    assert_eq!(
        fetch_node_info(handle, node_id).await.parent_id,
        ROOT_NODE,
        "the refused move must leave the node where it was"
    );
    release(handle, store_handle_id);
}

/// A discarded node is not merely the wrong kind: discarding replaces its flags
/// wholesale, so it reads back as an ordinary empty directory and has to be refused on
/// its own terms or the caller is sent after a node that is simply gone.
#[tokio::test]
async fn move_rejects_a_discarded_node() {
    let partition = Partition::from([0x7eu8; 16]);
    let (handle, store_handle_id) = load_handle("move-discarded", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    // Everything this test needs is allocated before the discard: a discarded slot goes
    // straight back on the free list, so the next add would take the very id under test.
    let other = seed(handle, ROOT_NODE, "other.bin", LoreNodeType::File).await;
    settle(handle, &[destination, other]).await;
    let node_id = seed(handle, ROOT_NODE, "fresh.bin", LoreNodeType::File).await;
    run_delete(handle, node_id).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "fresh.bin")]).await;
    assert_ne!(status, 0, "a discarded node must not be movable");
    let reason = complete_message(&events);
    assert!(
        reason.contains("has been deleted"),
        "the discard must be the reason given, got {reason:?}"
    );

    let (status, events) = run_move(handle, vec![entry(11, other, node_id, "other.bin")]).await;
    assert_ne!(status, 0, "and must not be a destination either");
    let reason = complete_message(&events);
    assert!(
        reason.contains("destination parent has been deleted"),
        "the destination end must be refused for the discard too, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// A slot the allocator never handed out reads back zeroed, which is an ordinary
/// directory — so both ends of a move refuse it as unnamed rather than as a kind, which
/// is the reason a caller passing a fabricated id needs to see.
#[tokio::test]
async fn move_rejects_ids_on_an_unallocated_slot() {
    let partition = Partition::from([0x7fu8; 16]);
    let (handle, store_handle_id) = load_handle("move-unallocated", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;

    let (status, events) = run_move(handle, vec![entry(10, 400, destination, "data.bin")]).await;
    assert_ne!(status, 0, "an unallocated slot must not be movable");
    let reason = complete_message(&events);
    assert!(
        reason.contains("node id does not resolve to a named node"),
        "the node end must be refused as unnamed, got {reason:?}"
    );

    let (status, events) = run_move(handle, vec![entry(11, node_id, 400, "data.bin")]).await;
    assert_ne!(status, 0, "an unallocated slot must not be a destination");
    let reason = complete_message(&events);
    assert!(
        reason.contains("destination parent id does not resolve to a named node"),
        "the destination end must be refused as unnamed too, got {reason:?}"
    );
    release(handle, store_handle_id);
}

/// From the second entry landing in one destination, names are checked against a
/// snapshot of its children rather than a fresh walk. Same rejection, different code
/// path — and the path a batch filling one directory actually takes.
#[tokio::test]
async fn move_rejects_a_taken_name_through_the_destination_snapshot() {
    let partition = Partition::from([0x80u8; 16]);
    let (handle, store_handle_id) = load_handle("move-snapshot-collision", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let occupant = seed(handle, destination, "taken.bin", LoreNodeType::File).await;
    let first = seed(handle, ROOT_NODE, "one.bin", LoreNodeType::File).await;
    let second = seed(handle, ROOT_NODE, "two.bin", LoreNodeType::File).await;
    settle(handle, &[destination, occupant, first, second]).await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, first, destination, "fresh.bin"),
            entry(11, second, destination, "taken.bin"),
        ],
    )
    .await;
    assert_ne!(status, 0, "the taken name must be refused");
    assert_eq!(
        move_outcomes(&events),
        vec![(11, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the entry that took it is the one refused"
    );
    assert!(
        complete_message(&events).contains("already holds that name"),
        "the collision must be refused on its own terms"
    );
    assert_eq!(
        children_of(handle, destination).await.len(),
        1,
        "a refused batch moves nothing, including the entry that passed"
    );
    release(handle, store_handle_id);
}

/// Sibling names collide case-insensitively, because the name hash they are compared
/// by is case-insensitive — the same rule `add` applies.
#[tokio::test]
async fn move_rejects_a_name_a_child_holds_in_another_case() {
    let partition = Partition::from([0x81u8; 16]);
    let (handle, store_handle_id) = load_handle("move-case-collision", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let occupant = seed(handle, destination, "Data.bin", LoreNodeType::File).await;
    let node_id = seed(handle, ROOT_NODE, "other.bin", LoreNodeType::File).await;
    settle(handle, &[destination, occupant, node_id]).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_ne!(
        status, 0,
        "a name differing only in case must still collide"
    );
    assert!(
        complete_message(&events).contains("already holds that name"),
        "the collision must be refused on its own terms"
    );
    release(handle, store_handle_id);
}

/// A directory this handle added takes a node the revision holds: the pair is what the
/// commit freezes together, the added directory carrying its own addition and the moved
/// node its move.
#[tokio::test]
async fn move_lands_a_settled_node_under_a_directory_this_handle_added() {
    let partition = Partition::from([0x82u8; 16]);
    let (handle, store_handle_id) = load_handle("move-into-added", partition).await;

    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[node_id]).await;
    let destination = seed(handle, ROOT_NODE, "fresh-dir", LoreNodeType::Directory).await;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(status, 0, "an added directory must be able to take a node");
    assert_eq!(
        children_of(handle, destination).await,
        vec![(node_id, LoreNodeStagedAction::Move as u32)],
        "the node keeps its own record under a parent that is itself an addition"
    );
    assert_eq!(
        fetch_node_info(handle, destination).await.staged_action,
        LoreNodeStagedAction::Add as u32,
        "and the destination stays an addition"
    );
    release(handle, store_handle_id);
}

/// The subtree walk reads each node's own staging state rather than inheriting the
/// parent's, so a child added in this handle stays an addition while the directory
/// around it becomes a move.
#[tokio::test]
async fn an_addition_inside_a_moved_directory_stays_an_addition() {
    let partition = Partition::from([0x83u8; 16]);
    let (handle, store_handle_id) = load_handle("move-added-child", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let directory = seed(handle, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let settled_child = seed(handle, directory, "old.bin", LoreNodeType::File).await;
    settle(handle, &[destination, directory, settled_child]).await;
    let added_child = seed(handle, directory, "new.bin", LoreNodeType::File).await;

    let (status, _events) = run_move(handle, vec![entry(10, directory, destination, "dir")]).await;
    assert_eq!(status, 0, "moving the directory must succeed");

    assert_eq!(
        fetch_node_info(handle, added_child).await.staged_action,
        LoreNodeStagedAction::Add as u32,
        "a child this handle added is in no revision a move could be recorded against"
    );
    assert_eq!(
        fetch_node_info(handle, settled_child).await.staged_action,
        LoreNodeStagedAction::Move as u32,
        "while a child the revision holds is recorded as moved"
    );
    release(handle, store_handle_id);
}

/// A node can be moved again from where a move left it. The second unlink walks a chain
/// the first prepended into, which is the case a first move never reaches: the node it
/// takes out is at the head.
#[tokio::test]
async fn a_node_can_be_moved_again_from_where_the_first_move_left_it() {
    let partition = Partition::from([0x84u8; 16]);
    let (handle, store_handle_id) = load_handle("move-twice", partition).await;

    let first_stop = seed(handle, ROOT_NODE, "b", LoreNodeType::Directory).await;
    let second_stop = seed(handle, ROOT_NODE, "c", LoreNodeType::Directory).await;
    let source = seed(handle, ROOT_NODE, "a", LoreNodeType::Directory).await;
    let travelling = seed(handle, source, "x.bin", LoreNodeType::File).await;
    let staying = seed(handle, source, "y.bin", LoreNodeType::File).await;
    settle(
        handle,
        &[first_stop, second_stop, source, travelling, staying],
    )
    .await;
    let file_id = fetch_node_info(handle, travelling).await.file_id;

    let (status, _events) = run_move(
        handle,
        vec![
            entry(10, travelling, first_stop, "x.bin"),
            entry(11, staying, first_stop, "y.bin"),
        ],
    )
    .await;
    assert_eq!(status, 0, "the first move must succeed");
    assert_eq!(
        children_of(handle, first_stop)
            .await
            .into_iter()
            .map(|(node_id, _)| node_id)
            .collect::<Vec<_>>(),
        vec![staying, travelling],
        "the second entry prepends over the first, leaving it at the tail"
    );

    let (status, _events) =
        run_move(handle, vec![entry(12, travelling, second_stop, "x.bin")]).await;
    assert_eq!(
        status, 0,
        "moving it on from the tail of that chain must succeed"
    );
    assert_eq!(
        children_of(handle, first_stop).await,
        vec![(staying, LoreNodeStagedAction::Move as u32)],
        "the chain must close over the node that left it"
    );
    assert_eq!(
        children_of(handle, second_stop).await,
        vec![(travelling, LoreNodeStagedAction::Move as u32)],
        "and the node must be listed where it went"
    );
    assert_eq!(
        fetch_node_info(handle, travelling).await.file_id,
        file_id,
        "two moves are still one identity"
    );
    release(handle, store_handle_id);
}

/// The parent a node leaves holds a different child set afterwards, so the address a
/// commit derives for it changes — and a commit skips rehashing a directory that is not
/// staged. Nothing else in the move marks it, which is why the move does.
#[tokio::test]
async fn the_parent_a_node_left_is_rehashed_by_the_commit() {
    let partition = Partition::from([0x85u8; 16]);
    let (handle, store_handle_id) = load_handle("move-source-rehash", partition).await;

    let source = seed(handle, ROOT_NODE, "src", LoreNodeType::Directory).await;
    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, source, "data.bin", LoreNodeType::File).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let before = fetch_node_info(handle, source).await.address;
    assert!(
        !before.hash.is_zero(),
        "the fixture must start from a directory the commit has hashed"
    );
    let destination_before = fetch_node_info(handle, destination).await.address;

    let (status, _events) =
        run_move(handle, vec![entry(10, node_id, destination, "data.bin")]).await;
    assert_eq!(status, 0, "moving the file out must succeed");
    run_commit(handle, 2).await;

    assert_ne!(
        fetch_node_info(handle, source).await.address.hash,
        before.hash,
        "the parent that lost the child must be rehashed, or the revision carries a \
             directory hash that no longer describes its children"
    );
    assert_ne!(
        fetch_node_info(handle, destination).await.address.hash,
        destination_before.hash,
        "and the parent that gained it must be rehashed too"
    );
    release(handle, store_handle_id);
}

/// The snapshot is searched rather than scanned, so the search has to find every node
/// under a name — settled siblings can share one, which is what the commit's validator
/// exists to refuse.
#[test]
fn snapshot_holders_finds_every_node_under_one_name() {
    let names: Vec<(u64, NodeID)> = vec![(1, 10), (5, 20), (5, 21), (9, 30)];

    assert_eq!(
        snapshot_holders(&names, 5).collect::<Vec<_>>(),
        vec![20, 21],
        "both holders of one name must be found"
    );
    assert_eq!(
        snapshot_holders(&names, 1).collect::<Vec<_>>(),
        vec![10],
        "including the first entry"
    );
    assert_eq!(
        snapshot_holders(&names, 9).collect::<Vec<_>>(),
        vec![30],
        "and the last"
    );
    assert!(
        snapshot_holders(&names, 4).next().is_none(),
        "a name nothing holds finds nothing between the ones that do"
    );
    assert!(
        snapshot_holders(&names, 20).next().is_none(),
        "or past the end"
    );
    assert!(
        snapshot_holders(&[], 1).next().is_none(),
        "an empty destination holds no name at all"
    );
}

/// A batch that reorganizes a tree moves a directory and one of its own children in the
/// same call. The child leaves the subtree its parent's move recorded, so its own entry
/// has to be what decides where it ends up and what it is recorded as.
#[tokio::test]
async fn move_takes_a_directory_and_one_of_its_children_in_one_batch() {
    let partition = Partition::from([0x86u8; 16]);
    let (handle, store_handle_id) = load_handle("move-parent-and-child", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let elsewhere = seed(handle, ROOT_NODE, "other", LoreNodeType::Directory).await;
    let directory = seed(handle, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let staying = seed(handle, directory, "stays.bin", LoreNodeType::File).await;
    let leaving = seed(handle, directory, "leaves.bin", LoreNodeType::File).await;
    settle(
        handle,
        &[destination, elsewhere, directory, staying, leaving],
    )
    .await;

    let (status, events) = run_move(
        handle,
        vec![
            entry(10, directory, destination, "dir"),
            entry(11, leaving, elsewhere, "leaves.bin"),
        ],
    )
    .await;
    assert_eq!(status, 0, "a batch reorganizing a tree must succeed");
    assert_eq!(
        move_outcomes(&events),
        vec![
            (10, directory, LoreErrorCode::None),
            (11, leaving, LoreErrorCode::None),
        ],
        "both entries report their own node"
    );

    assert_eq!(
        fetch_node_info(handle, directory).await.parent_id,
        destination,
        "the directory must have moved"
    );
    assert_eq!(
        children_of(handle, directory).await,
        vec![(staying, LoreNodeStagedAction::Move as u32)],
        "and taken only the child that had no entry of its own"
    );
    assert_eq!(
        children_of(handle, elsewhere).await,
        vec![(leaving, LoreNodeStagedAction::Move as u32)],
        "while the child with an entry went where its entry said"
    );
    release(handle, store_handle_id);
}

/// A batch takes the moves permit before it checks its entries, so it checks them against
/// the tree as the permit's previous holder, and any call running meanwhile, left it: here a
/// delete, which takes the permit too and waits for it first, lands while the batch waits, and
/// the batch refuses the deleted node as a bad argument. Checked before the permit, the entry
/// would pass and its move then fail as internal.
#[tokio::test]
async fn a_batch_checks_its_entries_after_it_takes_the_moves_permit() {
    use futures::FutureExt as _;

    let partition = Partition::from([0x87u8; 16]);
    let (handle, store_handle_id) = load_handle("move-permit-placement", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "data.bin", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;

    let state = rt_handle::lookup(handle)
        .expect("the handle must resolve")
        .state_for_tests();
    let permit = state.moves_permit().await.expect("the moves permit");
    // The delete in a task of its own, queued on the permit before the batch.
    #[allow(clippy::disallowed_methods)]
    let delete = tokio::spawn(run_delete(handle, node_id));
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(
        !delete.is_finished(),
        "the delete must wait for the moves permit"
    );
    let mut batch = std::pin::pin!(run_move(
        handle,
        vec![entry(10, node_id, destination, "data.bin")]
    ));
    for _ in 0..64 {
        assert!(
            batch.as_mut().now_or_never().is_none(),
            "the batch must wait for the moves permit"
        );
        tokio::task::yield_now().await;
    }
    drop(permit);
    delete.await.expect("the delete's task");

    let (status, events) = batch.await;
    assert_ne!(status, 0, "the deleted node must not move");
    assert_eq!(
        move_outcomes(&events),
        vec![(10, INVALID_NODE, LoreErrorCode::InvalidArguments)],
        "the entry must be refused as checked, not fail as applied"
    );
    assert_eq!(fetch_node_info(handle, node_id).await.parent_id, ROOT_NODE);
    release(handle, store_handle_id);
}

/// A moved and renamed file keeps its whole mode, the bits Lore reserves beside the caller's, as
/// it keeps its file id.
#[tokio::test]
async fn move_keeps_the_whole_mode_of_the_file() {
    let partition = Partition::from([0x8bu8; 16]);
    let (handle, store_handle_id) = load_handle("move-mode-bits", partition).await;

    let destination = seed(handle, ROOT_NODE, "dst", LoreNodeType::Directory).await;
    let node_id = seed(handle, ROOT_NODE, "art.psd", LoreNodeType::File).await;
    settle(handle, &[destination, node_id]).await;
    set_mode_bits(handle, node_id, NodeFileMode::UNMERGEABLE).await;
    let before = stored_mode(handle, node_id).await;

    let (status, events) =
        run_move(handle, vec![entry(10, node_id, destination, "renamed.psd")]).await;
    assert_eq!(status, 0, "moving the file must succeed, got {events:?}");
    assert_eq!(stored_mode(handle, node_id).await, before);
    assert_eq!(
        before & NodeFileMode::UNMERGEABLE,
        NodeFileMode::UNMERGEABLE
    );
    release(handle, store_handle_id);
}
