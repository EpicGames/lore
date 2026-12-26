// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Fixtures and event readers the revision tree verbs' tests share: loading a handle, settling
//! and listing nodes, and reading the events a verb sends. The harness every dispatch wrapper's
//! tests share is `call::test_support`.

use std::sync::Arc;

use lore::call::setup_execution;
use lore::interface::LoreGlobalArgs;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::LoreRevisionTreeAddEntry;
use lore::revision_tree::add::add;
use lore::revision_tree::commit::LoreRevisionTreeCommitArgs;
use lore::revision_tree::commit::LoreRevisionTreeCommitOptions;
use lore::revision_tree::commit::commit;
use lore::revision_tree::delete::LoreRevisionTreeDeleteArgs;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::delete::delete;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddArgs;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddEntry;
use lore::revision_tree::link_add::link_add;
use lore::revision_tree::link_list::LoreRevisionTreeLinkListArgs;
use lore::revision_tree::link_list::link_list;
use lore::revision_tree::link_update::LoreRevisionTreeLinkUpdateArgs;
use lore::revision_tree::link_update::LoreRevisionTreeLinkUpdateEntry;
use lore::revision_tree::link_update::link_update;
use lore::revision_tree::list_children::LoreRevisionTreeListChildrenArgs;
use lore::revision_tree::list_children::list_children;
use lore::revision_tree::load::LoreRevisionTreeLoadArgs;
use lore::revision_tree::load::load;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetArgs;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetEntry;
use lore::revision_tree::metadata_set::metadata_set;
use lore::revision_tree::modify::LoreRevisionTreeModifyArgs;
use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
use lore::revision_tree::modify::modify;
use lore::revision_tree::node_info::LoreRevisionTreeNodeInfoArgs;
use lore::revision_tree::node_info::node_info;
use lore::storage::handle as storage_handle;
use lore::storage::handle::LoreStore;
use lore::storage::obliterate::LoreStorageObliterateArgs;
use lore::storage::obliterate::LoreStorageObliterateItem;
use lore::storage::obliterate::obliterate;
use lore::storage::store::in_memory_for_tests;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeChildEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeNodeInfoEventData;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkFlags;
use lore_revision::metadata::BRANCH;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeExtFlags;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Ext;
use lore_revision::state::LinkReference;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_storage::hash::hash_string;

use crate::call::test_support::Recorded;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;

/// The handle id of the first `RevisionTreeLoaded` event in `events`.
pub(crate) fn loaded_handle_id(events: &[LoreEvent]) -> Option<u64> {
    events.iter().find_map(|event| match event {
        LoreEvent::RevisionTreeLoaded(data) => Some(data.handle_id),
        _ => None,
    })
}

/// The batch id and error code of every `RevisionTreeBatchComplete` event in `events`, in order.
pub(crate) fn batch_outcomes(events: &[LoreEvent]) -> Vec<(u64, LoreErrorCode)> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeBatchComplete(data) => Some((data.batch_id, data.error_code)),
            _ => None,
        })
        .collect()
}

/// The first `RevisionTreeNodeInfo` event in `events`.
pub(crate) fn node_info_event(events: &[LoreEvent]) -> Option<&LoreRevisionTreeNodeInfoEventData> {
    events.iter().find_map(|event| match event {
        LoreEvent::RevisionTreeNodeInfo(data) => Some(data),
        _ => None,
    })
}

/// The node id and error code of the first `RevisionTreeAddComplete` event for entry `id`.
pub(crate) fn add_outcome(events: &[LoreEvent], id: u64) -> Option<(NodeID, LoreErrorCode)> {
    events.iter().find_map(|event| match event {
        LoreEvent::RevisionTreeAddComplete(data) if data.entry_id == id => {
            Some((data.node_id, data.error_code))
        }
        _ => None,
    })
}

/// The node id of every `RevisionTreeAddComplete` event in `events` that reports no error, in
/// order.
pub(crate) fn added_nodes(events: &[LoreEvent]) -> Vec<NodeID> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeAddComplete(data) if data.error_code == LoreErrorCode::None => {
                Some(data.node_id)
            }
            _ => None,
        })
        .collect()
}

/// The handle of a revision tree loaded at `revision` of `repository` on the storage handle
/// `store`. Panics unless the load succeeds.
pub(crate) async fn load_tree_at(
    store: LoreStore,
    repository: Partition,
    revision: Hash,
) -> LoreRevisionTree {
    let (events, callback) = recording_callback();
    let status = load(
        LoreGlobalArgs::default(),
        LoreRevisionTreeLoadArgs {
            store,
            repository,
            revision_hash: revision,
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "loading the revision tree must succeed");
    let handle_id =
        loaded_handle_id(&events.lock().unwrap()).expect("the load must emit RevisionTreeLoaded");
    LoreRevisionTree { handle_id }
}

/// [`load_tree_at`] the zero revision.
pub(crate) async fn load_tree(store: LoreStore, repository: Partition) -> LoreRevisionTree {
    load_tree_at(store, repository, Hash::default()).await
}

/// Loads a revision tree on a new in-memory store named `label`, and returns the handle with the
/// store's handle id.
pub(crate) async fn load_handle(label: &str, repository: Partition) -> (LoreRevisionTree, u64) {
    let store_handle = storage_handle::register(in_memory_for_tests(label).await);
    (
        load_tree(store_handle, repository).await,
        store_handle.handle_id,
    )
}

/// Moves `node` under `destination` as `name` in a call of its own, which must succeed.
pub(crate) async fn move_into(
    handle: LoreRevisionTree,
    node: NodeID,
    destination: NodeID,
    name: &str,
) {
    use lore::revision_tree::move_node::LoreRevisionTreeMoveArgs;
    use lore::revision_tree::move_node::LoreRevisionTreeMoveEntry;
    use lore::revision_tree::move_node::move_node;

    let status = move_node(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMoveArgs {
            batch_id: 3,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMoveEntry {
                entry_id: 1,
                node_id: node,
                destination_parent_id: destination,
                dst_name: LoreString::from_str(name),
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "the move into {destination} must succeed");
}

/// Unregisters the revision tree `handle` and the store handle `store_handle_id`.
pub(crate) fn release(handle: LoreRevisionTree, store_handle_id: u64) {
    rt_handle::unregister(handle);
    storage_handle::unregister(LoreStore {
        handle_id: store_handle_id,
    });
}

/// How many revision trees are loaded on the storage handle `store`.
pub(crate) fn trees_on(store: LoreStore) -> usize {
    let store = storage_handle::lookup(store).expect("the storage handle resolves");
    rt_handle::REGISTRY
        .iter()
        .filter(|entry| Arc::ptr_eq(&entry.store_internal, &store))
        .count()
}

/// The state and repository context behind the revision tree `handle`.
pub(crate) fn handle_state(handle: LoreRevisionTree) -> (Arc<State>, Arc<RepositoryContext>) {
    let entry = rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered");
    (entry.state_for_tests(), entry.repository_context.clone())
}

/// Commit-free stand-in for a node the loaded revision holds: clears the staging flags an add
/// left on `node_ids`, which is what commit does to everything it writes.
pub(crate) async fn settle(handle: LoreRevisionTree, node_ids: &[NodeID]) {
    let internal = rt_handle::lookup(handle).expect("the handle must resolve");
    for node_id in node_ids {
        let block_index = NodeBlock::index(*node_id);
        let block = internal
            .state_for_tests()
            .block(internal.repository_context.clone(), block_index)
            .await
            .expect("the block must be readable");
        let mut writer = block.write_for_tests();
        writer.node(Node::index(*node_id)).clear_all_change_flags();
    }
}

/// Sets `bits` in the mode of `node_id`, as Lore sets the bits it reserves, which no verb of the
/// revision tree API takes.
pub(crate) async fn set_mode_bits(handle: LoreRevisionTree, node_id: NodeID, bits: u16) {
    let (state, repository) = handle_state(handle);
    let block = state
        .block(repository, NodeBlock::index(node_id))
        .await
        .expect("the block must be readable");
    block.write_for_tests().node(Node::index(node_id)).mode |= bits;
}

/// The mode the tree holds for `node_id`, every bit of it.
pub(crate) async fn stored_mode(handle: LoreRevisionTree, node_id: NodeID) -> u16 {
    let (state, repository) = handle_state(handle);
    state
        .node(repository, node_id)
        .await
        .expect("the node must be readable")
        .mode
}

/// Every child the listing reports for `parent`, as `(node_id, staged_action)`.
pub(crate) async fn children_of(handle: LoreRevisionTree, parent: NodeID) -> Vec<(NodeID, u32)> {
    listed_children(handle, parent)
        .await
        .into_iter()
        .map(|child| (child.node_id, child.staged_action))
        .collect()
}

/// Every record the listing reports for the children of `parent`.
pub(crate) async fn listed_children(
    handle: LoreRevisionTree,
    parent: NodeID,
) -> Vec<LoreRevisionTreeChildEventData> {
    let (events, callback) = recording_callback();
    let status = list_children(
        LoreGlobalArgs::default(),
        LoreRevisionTreeListChildrenArgs {
            id: 5,
            handle,
            parent_node_id: parent,
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "listing children must succeed");
    take_recorded(&events)
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeChild(data) => Some(data.clone()),
            _ => None,
        })
        .collect()
}

/// Names `branch` as the branch `handle` commits to, asserting that it is named. A handle loaded
/// from the zero revision has no parent revision to read one from and must be told.
pub(crate) async fn set_branch(handle: LoreRevisionTree, branch: Context) {
    let (sink, callback) = recording_callback();
    let status = metadata_set(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMetadataSetArgs {
            batch_id: 800,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMetadataSetEntry {
                entry_id: 1,
                key: LoreString::from_str(BRANCH),
                value: LoreMetadata::Context(branch),
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "setting the branch must succeed, got {events:?}");
}

/// Commits `handle` as the call `id`, asserting that the commit succeeds, and returns the
/// revision it committed.
pub(crate) async fn run_commit(handle: LoreRevisionTree, id: u64) -> Hash {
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
    events
        .iter()
        .find_map(|event| match event {
            LoreEvent::RevisionTreeCommitComplete(data) if data.id == id => {
                Some(data.revision_hash)
            }
            _ => None,
        })
        .expect("the commit must report its revision")
}

/// Moves `directory` under the root, renamed `name`, with `children`, the nodes below it, as a
/// scan marks a move it finds in a working tree: each is marked dirty-moved, none staged.
pub(crate) async fn dirty_move(
    handle: LoreRevisionTree,
    directory: NodeID,
    name: &str,
    children: &[NodeID],
) {
    let (state, repository) = handle_state(handle);
    lore_base::runtime::LORE_CONTEXT
        .scope(
            lore::call::setup_execution(LoreGlobalArgs::default(), None),
            async move {
                let moved =
                    Mark::dirty(NodeFlags::DirtyMove, Ext::Set(NodeExtFlags::NoFlags), true);
                state
                    .node_move(
                        repository.clone(),
                        directory,
                        ROOT_NODE,
                        NameChange::Rename(name),
                        moved,
                    )
                    .await
                    .expect("the dirty move of the directory");
                for &child in children {
                    state
                        .node_mark(&repository, child, moved)
                        .await
                        .expect("the dirty move of a child");
                }
            },
        )
        .await;
}

/// The record `node_info` reports for `node_id`.
pub(crate) async fn fetch_node_info(
    handle: LoreRevisionTree,
    node_id: NodeID,
) -> LoreRevisionTreeNodeInfoEventData {
    let (events, callback) = recording_callback();
    node_info(
        LoreGlobalArgs::default(),
        LoreRevisionTreeNodeInfoArgs {
            id: 7,
            handle,
            node_id,
        },
        callback,
    )
    .await;
    node_info_event(&take_recorded(&events))
        .expect("node_info must emit a record")
        .clone()
}

/// Asserts that `events` holds the entries' terminals, then the batch terminal, then `Complete`,
/// in that order. `is_entry` picks the entries' terminal events.
pub(crate) fn assert_entries_then_batch_then_complete(
    events: &Recorded,
    is_entry: impl Fn(&LoreEvent) -> bool,
) {
    let batch_at = events
        .iter()
        .position(|event| matches!(event, LoreEvent::RevisionTreeBatchComplete(_)))
        .expect("the batch terminal must fire");
    let complete_at = events
        .iter()
        .position(|event| matches!(event, LoreEvent::Complete(_)))
        .expect("Complete must fire");
    let last_entry_at = events
        .iter()
        .rposition(is_entry)
        .expect("the entries must report");
    assert!(
        last_entry_at < batch_at && batch_at < complete_at,
        "order must be entries, then the batch terminal, then Complete: {events:?}"
    );
}

/// Commits the tree behind `handle` on a new branch, and returns the revision. Panics unless the
/// commit succeeds.
pub(crate) async fn commit_on_new_branch(handle: LoreRevisionTree) -> Hash {
    set_branch(handle, BranchId::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 990).await
}

/// Adds `entry` alone to the tree behind `handle` through the add verb, and returns the node id it
/// reports. Panics unless the add succeeds.
pub(crate) async fn add_one(handle: LoreRevisionTree, entry: LoreRevisionTreeAddEntry) -> NodeID {
    let entry_id = entry.entry_id;
    let (sink, callback) = recording_callback();
    let status = add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeAddArgs {
            batch_id: 980,
            handle,
            entries: LoreArray::from_vec(vec![entry]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "the add must succeed, got {events:?}");
    let (node_id, error_code) =
        add_outcome(&events, entry_id).expect("the add must report the node");
    assert_eq!(
        error_code,
        LoreErrorCode::None,
        "the add must report no error"
    );
    node_id
}

/// Adds the node `name` of `kind` under `parent` of the tree behind `handle`, and returns its node
/// id. Panics unless the add succeeds.
pub(crate) async fn seed(
    handle: LoreRevisionTree,
    parent: NodeID,
    name: &str,
    kind: LoreNodeType,
) -> NodeID {
    add_one(
        handle,
        LoreRevisionTreeAddEntry {
            entry_id: 1,
            parent_node_id: parent,
            parent_entry_index: 0,
            name: LoreString::from_str(name),
            kind: kind as u32,
            mode: 0o644,
            size: 10,
            address: Address {
                hash: Hash::from_u64(1),
                context: Context::from(uuid::Uuid::now_v7()),
            },
        },
    )
    .await
}

/// Adds the link node `name` under `parent` of the tree behind `handle`, mounting the folder
/// `source` of `revision` of `repository`, through the State alone, as a writer that keeps no link
/// list writes it: with no row, and reading nothing of the linked repository. Answers its node id.
pub(crate) async fn add_bare_link_node(
    handle: LoreRevisionTree,
    parent: NodeID,
    name: &str,
    (repository, revision, source): (RepositoryId, Hash, NodeID),
) -> NodeID {
    let (state, context) = handle_state(handle);
    let node = Node {
        flags: NodeFlags::Link.bits(),
        name_hash: hash_string(name),
        child: source,
        address: Address {
            hash: revision,
            context: Context::from(repository),
        },
        ..Default::default()
    };
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            async move {
                state
                    .node_add_staged(context, parent, node, name)
                    .await
                    .expect("adding the link node must succeed")
            },
        )
        .await
}

/// A link target no store holds, for a link node a test adds with no row through
/// [`add_bare_link_node`].
pub(crate) fn unread_link_target() -> (RepositoryId, Hash, NodeID) {
    (
        RepositoryId::from([0x5eu8; 16]),
        Hash::from_u64(1),
        ROOT_NODE,
    )
}

/// The record the tree behind `handle` holds for `node_id`.
pub(crate) async fn stored_node(handle: LoreRevisionTree, node_id: NodeID) -> Node {
    let (state, repository) = handle_state(handle);
    state
        .node(repository, node_id)
        .await
        .expect("the node must be readable")
}

/// A revision of a linked repository, committed on the store the tests link it from: the folder
/// `src` holding the file `lib.rs`, and the file `readme`, with the node ids each has in it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LinkedRepository {
    pub(crate) repository: RepositoryId,
    pub(crate) revision: Hash,
    pub(crate) src: NodeID,
    pub(crate) readme: NodeID,
}

/// Commits, on `store`, a revision of `repository` as [`LinkedRepository`] describes it, through a
/// revision tree of its own, and answers it. Each call commits another revision.
pub(crate) async fn commit_linked_repository(
    store: LoreStore,
    repository: RepositoryId,
) -> LinkedRepository {
    let handle = load_tree(store, repository).await;
    let src = seed(handle, ROOT_NODE, "src", LoreNodeType::Directory).await;
    seed(handle, src, "lib.rs", LoreNodeType::File).await;
    let readme = seed(handle, ROOT_NODE, "readme", LoreNodeType::File).await;
    let revision = commit_on_new_branch(handle).await;
    rt_handle::unregister(handle);
    LinkedRepository {
        repository,
        revision,
        src,
        readme,
    }
}

/// Commits, on `store`, a revision of `repository` holding, under its root, a folder of each of
/// `folders` with the file `f` in it, through a revision tree of its own loaded at the zero
/// revision, and answers it with the node id each folder has in it.
pub(crate) async fn commit_linked_folders(
    store: LoreStore,
    repository: RepositoryId,
    folders: &[&str],
) -> (Hash, Vec<NodeID>) {
    let handle = load_tree(store, repository).await;
    let mut nodes = Vec::with_capacity(folders.len());
    for folder in folders {
        let node = seed(handle, ROOT_NODE, folder, LoreNodeType::Directory).await;
        seed(handle, node, "f", LoreNodeType::File).await;
        nodes.push(node);
    }
    let revision = commit_on_new_branch(handle).await;
    rt_handle::unregister(handle);
    (revision, nodes)
}

/// The repository [`tree_with_linked`] loads its tree in.
pub(crate) const LINKED_TREE: [u8; 16] = [0x3c; 16];

/// A tree of [`LINKED_TREE`] loaded on a new store named `label`, with the store, and a committed
/// revision of each of `repositories` on that store ([`commit_linked_repository`]).
pub(crate) async fn tree_with_linked(
    label: &str,
    repositories: &[[u8; 16]],
) -> (LoreRevisionTree, LoreStore, Vec<LinkedRepository>) {
    let (handle, store_handle_id) = load_handle(label, Partition::from(LINKED_TREE)).await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let mut linked = Vec::new();
    for repository in repositories {
        linked.push(commit_linked_repository(store, RepositoryId::from(*repository)).await);
    }
    (handle, store, linked)
}

/// A link entry of the add verb, `entry_id`, adding the link `name` under `parent` that pins
/// `revision` of `repository`.
pub(crate) fn link_entry(
    entry_id: u64,
    parent: NodeID,
    name: &str,
    (repository, revision): (RepositoryId, Hash),
) -> LoreRevisionTreeAddEntry {
    LoreRevisionTreeAddEntry {
        entry_id,
        parent_node_id: parent,
        parent_entry_index: 0,
        name: LoreString::from_str(name),
        kind: LoreNodeType::Link as u32,
        mode: 0,
        size: 0,
        address: Address {
            hash: revision,
            context: Context::from(repository),
        },
    }
}

/// An entry of the link add verb, `entry_id`, adding the link `name` under `parent` that pins
/// `linked`, follows `branch` with `flags` and exposes `source`.
pub(crate) fn link_add_entry(
    entry_id: u64,
    parent: NodeID,
    name: &str,
    linked: &LinkedRepository,
    (branch, flags, source): (BranchId, u32, NodeID),
) -> LoreRevisionTreeLinkAddEntry {
    LoreRevisionTreeLinkAddEntry {
        entry_id,
        parent_node_id: parent,
        name: LoreString::from_str(name),
        repository: linked.repository,
        revision: linked.revision,
        branch,
        flags,
        source_node_id: source,
    }
}

/// The batch id [`run_add`] and [`run_link_add`] submit under.
pub(crate) const ADD_BATCH_ID: u64 = 720;

/// Adds `entries` to the tree behind `handle` as the batch [`ADD_BATCH_ID`], and returns the
/// status and the events.
pub(crate) async fn run_add(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeAddEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeAddArgs {
            batch_id: ADD_BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// Adds the links `entries` to the tree behind `handle` through `link_add`, as the batch
/// [`ADD_BATCH_ID`], and returns the status and the events.
pub(crate) async fn run_link_add(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeLinkAddEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = link_add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeLinkAddArgs {
            batch_id: ADD_BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// Adds the link `entry` alone to the tree behind `handle` through `link_add`, and returns the node
/// id it reports. Panics unless the add succeeds.
pub(crate) async fn link_add_one(
    handle: LoreRevisionTree,
    entry: LoreRevisionTreeLinkAddEntry,
) -> NodeID {
    let entry_id = entry.entry_id;
    let (status, events) = run_link_add(handle, vec![entry]).await;
    assert_eq!(status, 0, "the link add must succeed, got {events:?}");
    let (node_id, error_code) =
        add_outcome(&events, entry_id).expect("the link add must report the node");
    assert_eq!(error_code, LoreErrorCode::None, "got {events:?}");
    node_id
}

/// The batch id [`run_modify`] and [`run_link_update`] submit under.
pub(crate) const MODIFY_BATCH_ID: u64 = 900;

/// Modifies `entries` in the tree behind `handle` as the batch [`MODIFY_BATCH_ID`], and returns the
/// status and the events.
pub(crate) async fn run_modify(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeModifyEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = modify(
        LoreGlobalArgs::default(),
        LoreRevisionTreeModifyArgs {
            batch_id: MODIFY_BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// Updates the links of `entries` in the tree behind `handle` through `link_update`, as the batch
/// [`MODIFY_BATCH_ID`], and returns the status and the events.
pub(crate) async fn run_link_update(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeLinkUpdateEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = link_update(
        LoreGlobalArgs::default(),
        LoreRevisionTreeLinkUpdateArgs {
            batch_id: MODIFY_BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// The entry id, node id and code of every `RevisionTreeModifyComplete` event in `events`, in
/// order.
pub(crate) fn modify_outcomes(events: &[LoreEvent]) -> Vec<(u64, NodeID, LoreErrorCode)> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeModifyComplete(data) => {
                Some((data.entry_id, data.node_id, data.error_code))
            }
            _ => None,
        })
        .collect()
}

/// The batch id [`run_delete`] submits under.
pub(crate) const DELETE_BATCH_ID: u64 = 700;

/// Deletes the subtrees `entries` name from the tree behind `handle` as the batch
/// [`DELETE_BATCH_ID`], and returns the status and the events.
pub(crate) async fn run_delete(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeDeleteEntry>,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = delete(
        LoreGlobalArgs::default(),
        LoreRevisionTreeDeleteArgs {
            batch_id: DELETE_BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// Registers in the link list of the tree behind `handle` the row of the link of `repository` at
/// `node_id`, pinned at `revision` on `branch` with `flags`, as `lore link add` does.
pub(crate) async fn register_link_row(
    handle: LoreRevisionTree,
    node_id: NodeID,
    (repository, revision, branch): (RepositoryId, Hash, BranchId),
    flags: LinkFlags,
) {
    let (state, context) = handle_state(handle);
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            async move {
                state
                    .link_add(context, repository, branch, revision, node_id, flags)
                    .await
                    .expect("registering the link row must succeed");
            },
        )
        .await;
}

/// Registers in the link list of the tree behind `handle`, in one edit, a row of a repository no
/// test links at each of `nodes`.
pub(crate) async fn fill_link_list(handle: LoreRevisionTree, nodes: std::ops::Range<u32>) {
    let (state, context) = handle_state(handle);
    let rows: Vec<LinkReference> = nodes
        .map(|node| {
            LinkReference::new(
                RepositoryId::from([0x4eu8; 16]),
                BranchId::default(),
                Hash::from_u64(1),
                node,
                0,
            )
        })
        .collect();
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            state.link_register(context, &rows),
        )
        .await
        .expect("filling the link list");
}

/// Every row of the link list of the tree behind `handle`, in list order, as
/// `(repository, link node, revision, branch, flags)`.
pub(crate) async fn link_rows(
    handle: LoreRevisionTree,
) -> Vec<(RepositoryId, NodeID, Hash, BranchId, u32)> {
    let (state, context) = handle_state(handle);
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            async move {
                state
                    .link_list(context)
                    .await
                    .expect("the link list must be readable")
            },
        )
        .await
        .iter()
        .map(|row| {
            (
                row.repository(),
                row.local_node(),
                row.signature(),
                row.branch(),
                row.flags(),
            )
        })
        .collect()
}

/// Obliterates the link list of the revision the tree behind `handle` was loaded at from `store`,
/// in `partition`. Panics unless the obliterate succeeds.
pub(crate) async fn obliterate_link_list(
    handle: LoreRevisionTree,
    store: LoreStore,
    partition: Partition,
) {
    let (state, _) = handle_state(handle);
    let (sink, callback) = recording_callback();
    let status = obliterate(
        LoreGlobalArgs::default(),
        LoreStorageObliterateArgs {
            handle: store,
            items: LoreArray::from_vec(vec![LoreStorageObliterateItem {
                id: 1,
                partition,
                address: Address::zero_context_hash(state.link_list_hash()),
            }]),
        },
        callback,
    )
    .await;
    assert_eq!(
        status,
        0,
        "obliterating the link list must succeed, got {:?}",
        take_recorded(&sink)
    );
}

/// A link event's fields, `(id, node_id, repository, revision, branch, flags, source_node_id,
/// error_code)`.
pub(crate) type LinkEvent = (
    u64,
    NodeID,
    RepositoryId,
    Hash,
    BranchId,
    u32,
    NodeID,
    LoreErrorCode,
);

/// Every `RevisionTreeLink` event in `events`, in order.
pub(crate) fn link_events(events: &[LoreEvent]) -> Vec<LinkEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeLink(data) => Some((
                data.id,
                data.node_id,
                data.repository,
                data.revision,
                data.branch,
                data.flags,
                data.source_node_id,
                data.error_code,
            )),
            _ => None,
        })
        .collect()
}

/// Lists the links of the tree behind `handle` under the call id `id`.
pub(crate) async fn run_link_list(handle: LoreRevisionTree, id: u64) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = link_list(
        LoreGlobalArgs::default(),
        LoreRevisionTreeLinkListArgs { id, handle },
        callback,
    )
    .await;
    (status, take_recorded(&sink))
}

/// The links of a revision the fixture commits: `vendor/lib`, exposing the folder `src` of its pin,
/// `lib_source`, and following an explicit branch without auto-follow, and `tools`, exposing the
/// whole of its repository and following the branch of the revision holding it. Each pins a
/// revision of its repository committed on the same store ([`commit_linked_repository`]).
pub(crate) struct LinkedRevision {
    pub(crate) store: LoreStore,
    pub(crate) partition: Partition,
    pub(crate) revision: Hash,
    pub(crate) vendor: NodeID,
    pub(crate) lib: NodeID,
    pub(crate) tools: NodeID,
    pub(crate) lib_source: NodeID,
    pub(crate) lib_row: (RepositoryId, Hash, BranchId),
    pub(crate) tools_row: (RepositoryId, Hash, BranchId),
}

/// Commits, on a new in-memory store named `label`, a revision holding the links
/// [`LinkedRevision`] describes and a file, `lib` added through `link_add` and `tools` through the
/// add verb, and answers it with the handle that committed it, which then is that revision.
pub(crate) async fn linked_revision(
    label: &str,
    partition: Partition,
) -> (LinkedRevision, LoreRevisionTree) {
    let (handle, store_handle_id) = load_handle(label, partition).await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let lib_repository = commit_linked_repository(store, RepositoryId::from([0xa1u8; 16])).await;
    let tools_repository = commit_linked_repository(store, RepositoryId::from([0xa2u8; 16])).await;
    let lib_row = (
        lib_repository.repository,
        lib_repository.revision,
        BranchId::from([0xb1u8; 16]),
    );
    let tools_row = (
        tools_repository.repository,
        tools_repository.revision,
        BranchId::default(),
    );
    let vendor = seed(handle, ROOT_NODE, "vendor", LoreNodeType::Directory).await;
    let lib = link_add_one(
        handle,
        LoreRevisionTreeLinkAddEntry {
            entry_id: 1,
            parent_node_id: vendor,
            name: LoreString::from_str("lib"),
            repository: lib_row.0,
            revision: lib_row.1,
            branch: lib_row.2,
            flags: LinkFlags::DisableAutoFollow.bits(),
            source_node_id: lib_repository.src,
        },
    )
    .await;
    let tools = add_one(
        handle,
        link_entry(1, ROOT_NODE, "tools", (tools_row.0, tools_row.1)),
    )
    .await;
    seed(handle, ROOT_NODE, "a.txt", LoreNodeType::File).await;
    let revision = commit_on_new_branch(handle).await;
    (
        LinkedRevision {
            store,
            partition,
            revision,
            vendor,
            lib,
            tools,
            lib_source: lib_repository.src,
            lib_row,
            tools_row,
        },
        handle,
    )
}
