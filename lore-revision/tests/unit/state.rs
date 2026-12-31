// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(debug_assertions)]
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use bytes::Bytes;
#[cfg(debug_assertions)]
use futures::FutureExt;
use lore_base::error::Cancelled;
use lore_base::error::Damaged;
use lore_base::error::Disconnected;
use lore_base::error::Maintenance;
use lore_base::error::NotConnected;
use lore_base::error::NotSupported;
use lore_base::error::Oversized;
use lore_base::error::is_absent;
use lore_base::error::is_damaged;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::TypedBytes;
use lore_base::types::ZeroHeapAlloc;
use lore_error_set::prelude::*;
use lore_revision::change::FileAction;
use lore_revision::filter::FilterMode;
use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::immutable::ImmutableError;
use lore_revision::immutable::WriteToImmutable;
use lore_revision::instance::InstanceId;
use lore_revision::link::LinkFlags;
use lore_revision::lore::*;
use lore_revision::nametable::NameTable;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::state::allow_all_repositories;
use lore_revision::state::state_data_read_failure;
use lore_revision::util::path::RelativePath;
use lore_revision::util::path::RelativePathBuf;
use lore_storage::hash;
use lore_storage::test_util::ReadFault;
use zerocopy::FromZeros;

mod apply;
mod attach;
mod chain_log;
mod diff;
mod discard;
mod dump;
mod found;
mod hierarchy_walk;
mod introduced_names;
mod link_target;
mod lookup_index;
mod namespace;
mod pending;
mod relocate;
mod renumber;
mod reparent;
mod repository_tests;
mod save;
mod scoped_diff;
mod served;
mod stream;
mod sweep;
mod unserved;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// A staged state is staged on the revision it takes as its first parent, or as the second parent
/// of a merge reconciling divergent history, and on no other.
#[test]
fn a_state_is_staged_on_its_first_parent_or_the_revision_a_divergent_merge_reconciles() {
    let (current, other) = (Hash::from([1; 32]), Hash::from([2; 32]));
    let staged = lore_revision::state::State::new();
    staged.set_parent_self(current);
    let divergent = lore_revision::state::State::new();
    divergent.set_merge();
    divergent.set_parent_self(other);
    divergent.set_parent_other(current);
    let stale = lore_revision::state::State::new();
    stale.set_parent_self(other);

    assert!(staged.is_staged_on(current));
    assert!(divergent.is_staged_on(current));
    assert!(!stale.is_staged_on(current));
}

/// Each action the walk settles on records a dirty flag and the staged flag standing
/// for the same change.
#[test]
fn an_action_records_matching_dirty_and_staged_flags() {
    use lore_revision::node::NodeFlags;
    use lore_revision::state::SettledAction;

    for (action, dirty, staged) in [
        (
            SettledAction::Add,
            NodeFlags::DirtyAdd,
            NodeFlags::StagedAdd,
        ),
        (
            SettledAction::Modify,
            NodeFlags::DirtyModify,
            NodeFlags::StagedModify,
        ),
        (
            SettledAction::Move,
            NodeFlags::DirtyMove,
            NodeFlags::StagedMove,
        ),
        (
            SettledAction::Delete,
            NodeFlags::DirtyDelete,
            NodeFlags::StagedDelete,
        ),
    ] {
        assert_eq!(dirty, action.dirty(), "dirty flag for {action:?}");
        assert_eq!(staged, action.staged(), "staged flag for {action:?}");
    }
}

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::state::push_distinct;
use lore_revision::state::*;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;

/// The key every stored modification time is filed under. It has to stay the
/// digest over the path's own lowercase form, or a scan finds nothing it wrote
/// and rehashes every file in the repository.
fn mtime_key_reference(salt: &[u8], instance: InstanceId, path: &RelativePath) -> Hash {
    hash::hash_function_args_slice(
        salt,
        FILE_MTIME,
        instance.data(),
        path.as_str().to_lowercase().as_bytes(),
    )
}

/// Taking the fold [`RelativePath`] carries is only the same key as folding the
/// path here where the two folds agree, which above ASCII is not free: the
/// mapping can change a component's length and can depend on where in a word a
/// character falls.
#[test]
fn the_mtime_key_is_the_digest_over_the_paths_own_lowercase_form() {
    let salt = b"lore";
    let instance = InstanceId::default();
    for name in [
        "Rock.mesh",
        "Assets/Meshes/ROCK.MESH",
        "MIXED_Case-123/PATH/To.TXT",
        // Above ASCII: a fold that changes the length, one that depends on
        // position in a word, and one of each across a separator.
        "\u{0130}stanbul/Map.umap",
        "\u{039f}\u{0394}\u{039f}\u{03a3}",
        "\u{039f}\u{0394}\u{039f}\u{03a3}/Stra\u{00df}e/\u{1e9e}.uasset",
    ] {
        let path = RelativePath::new_from_initial_path(name).expect("a clean relative path");
        assert_eq!(
            file_modified_time_key(salt, instance, &path),
            mtime_key_reference(salt, instance, &path),
            "{name:?}"
        );
    }
}

/// A path built up a component at a time is what the clone and walk paths hand
/// in, and it folds each component as it is appended rather than the whole.
#[test]
fn a_pushed_path_keys_the_same_as_the_whole_of_it() {
    let salt = b"lore";
    let instance = InstanceId::default();
    let mut buf = RelativePathBuf::new();
    buf.push("\u{039f}\u{0394}\u{039f}\u{03a3}");
    buf.push("Stra\u{00df}E");
    buf.push("\u{0130}.uasset");
    let pushed = buf.freeze();
    assert_eq!(
        file_modified_time_key(salt, instance, &pushed),
        mtime_key_reference(salt, instance, &pushed)
    );
}

/// The lowercase form carries offsets of its own, since a fold can change a
/// component's byte length, so a path narrowed to a suffix has to key as that
/// suffix and not as a window into the wrong one.
#[test]
fn a_path_narrowed_to_a_suffix_keys_as_that_suffix() {
    let salt = b"lore";
    let instance = InstanceId::default();
    let mut narrowed = RelativePath::new_from_initial_path("\u{0130}\u{0130}/Assets/Rock.mesh")
        .expect("a clean relative path");
    narrowed.pop_root();
    assert_eq!(narrowed.as_str(), "Assets/Rock.mesh");
    let whole =
        RelativePath::new_from_initial_path("Assets/Rock.mesh").expect("a clean relative path");
    assert_eq!(
        file_modified_time_key(salt, instance, &narrowed),
        file_modified_time_key(salt, instance, &whole)
    );
    assert_eq!(
        file_modified_time_key(salt, instance, &narrowed),
        mtime_key_reference(salt, instance, &narrowed)
    );
}

#[test]
fn resolve_branch_returns_parent_when_branch_is_zero() {
    let link_ref = LinkReference {
        branch: BranchId::default(),
        ..LinkReference::default()
    };
    let parent = BranchId::from([1u8; 16]);
    assert_eq!(link_ref.resolve_branch(parent), parent);
}

#[test]
fn resolve_branch_returns_own_branch_when_non_zero() {
    let own_branch = BranchId::from([2u8; 16]);
    let link_ref = LinkReference {
        branch: own_branch,
        ..LinkReference::default()
    };
    let parent = BranchId::from([1u8; 16]);
    assert_eq!(link_ref.resolve_branch(parent), own_branch);
}

/// An auto-following link resolving to its parent's branch stores zero, whatever it stored
/// before. Another branch, or a link that does not follow, keeps the branch.
#[test]
fn branch_to_store_is_zero_only_for_an_auto_following_link_on_the_parent_branch() {
    let parent = BranchId::from([1u8; 16]);
    let other = BranchId::from([2u8; 16]);
    let follows = LinkFlags::NoFlags.bits();
    let pinned = LinkFlags::DisableAutoFollow.bits();
    for (stored, flags, branch, expected) in [
        (BranchId::default(), follows, parent, BranchId::default()),
        (parent, follows, parent, BranchId::default()),
        (other, follows, parent, BranchId::default()),
        (BranchId::default(), follows, other, other),
        (parent, pinned, parent, parent),
    ] {
        let link_ref = LinkReference {
            branch: stored,
            flags,
            ..LinkReference::default()
        };
        assert_eq!(
            link_ref.branch_to_store(branch, parent),
            expected,
            "stored {stored}, flags {flags}, resolving to {branch}"
        );
    }
}

/// A link named `name` pinned at `revision`, exposing node `child` of the linked State.
pub(crate) fn link(name: &str, revision: u8, child: NodeID) -> Node {
    Node {
        flags: NodeFlags::Link.bits(),
        name_hash: hash::hash_string(name),
        address: Address {
            hash: Hash::from([revision; 32]),
            ..Address::default()
        },
        child,
        ..Default::default()
    }
}

/// Adds files below `dir` until block `block` is full, answering them.
async fn fill(
    state: &State,
    repository: &Arc<RepositoryContext>,
    dir: NodeID,
    block: usize,
) -> Vec<NodeID> {
    let mut files = Vec::new();
    for index in 0.. {
        let name = format!("f{index}");
        let id = add(state, repository, dir, file(&name), &name).await;
        files.push(id);
        if NodeBlock::index(id) == block && Node::index(id) == BLOCK_NODE_COUNT - 1 {
            break;
        }
    }
    files
}

/// `node`'s record.
async fn record(state: &State, repository: &Arc<RepositoryContext>, node: NodeID) -> Node {
    state
        .node(repository.clone(), node)
        .await
        .expect("the node reads")
}

/// Runs two slow misses on `dir` so it crosses the second-slow-scan gate and builds its index.
pub(crate) async fn trigger_index(state: &State, repository: &Arc<RepositoryContext>, dir: NodeID) {
    for _ in 0..2 {
        assert!(
            state
                .find_subnode(
                    repository.clone(),
                    dir,
                    hash::hash_string("__trigger_absent__.txt")
                )
                .await
                .is_err()
        );
    }
}

/// The children of `parent`, head first, read from the records. Panics on a chain that cycles.
pub(crate) async fn chain(
    state: &State,
    repository: &Arc<RepositoryContext>,
    parent: NodeID,
) -> Vec<NodeID> {
    let mut cycle = SiblingCycleGuard::new(parent);
    let mut children = Vec::new();
    let mut next = record(state, repository, parent).await.child();
    while let Some(child) = next {
        assert!(cycle.observe(child).is_ok(), "the chain of {parent} cycles");
        children.push(child);
        next = record(state, repository, child).await.sibling();
    }
    children
}

/// The chain change count of directory `dir`.
pub(crate) async fn changes(
    state: &State,
    repository: &Arc<RepositoryContext>,
    dir: NodeID,
) -> u32 {
    state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the directory's block")
        .chain_changes(Node::index(dir))
}

/// The name of `node`.
pub(crate) async fn name(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
) -> String {
    state
        .node_name_clone(repository.clone(), node)
        .await
        .expect("the node's name")
}

/// Grows the name table of `node`'s block until it holds `room` bytes fewer than
/// [`NODE_NAME_MAX_SIZE`].
pub(crate) async fn fill_name_table(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    room: usize,
) {
    let block = state
        .block_with_nametable(repository.clone(), NodeBlock::index(node))
        .await
        .expect("the node's block");
    let mut writer = block.write_for_tests();
    let filler = "f".repeat(1000);
    let (offset, stored) = writer.node_name_store("f", 0, 0).expect("a name stores");
    let mut length = (offset + stored) as usize;
    while length + filler.len() + room <= NODE_NAME_MAX_SIZE {
        let (offset, stored) = writer
            .node_name_store(&filler, 0, 0)
            .expect("a name stores");
        length = (offset + stored) as usize;
    }
    let last = NODE_NAME_MAX_SIZE - room - length;
    if last > 0 {
        writer
            .node_name_store(&"f".repeat(last), 0, 0)
            .expect("the last name stores");
    }
}

/// The blocks the tree's unused chain reaches, in chain order, asserting none twice.
pub(crate) async fn unused_chain(state: &State, repository: &Arc<RepositoryContext>) -> Vec<usize> {
    let tree = state.tree(repository.clone()).await.expect("the tree");
    let mut chain = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut at = tree.block_unused_first;
    while (at as usize) < tree.block_count as usize {
        assert!(
            seen.insert(at),
            "block {at} is on the unused chain twice, after {chain:?}"
        );
        chain.push(at as usize);
        let block = state
            .block(repository.clone(), at as usize)
            .await
            .expect("the block");
        at = block.read().node_block().block_unused_next;
    }
    chain
}

/// The slots on block `index`'s free list, which holds as many as the block's count of unused
/// slots.
pub(crate) async fn free_list_slots(
    state: &State,
    repository: &Arc<RepositoryContext>,
    index: usize,
) -> std::collections::BTreeSet<usize> {
    let block = state
        .block(repository.clone(), index)
        .await
        .expect("the block");
    let reader = block.read();
    let data = reader.node_block();
    let free: std::collections::BTreeSet<usize> = data.free_list().collect();
    assert_eq!(
        free.len(),
        data.node_unused_count as usize,
        "the free list of block {index} doesn't hold the slots it counts: it holds a slot twice, or \
         stops before its end"
    );
    free
}

/// A sibling chain that leaves a block and comes back to it holds the block once, so its
/// name table loads once.
#[test]
fn a_chain_returning_to_a_block_holds_it_once() {
    let (first, second) = (NodeBlock::new_zeroed(), NodeBlock::new_zeroed());
    let mut blocks = Vec::new();
    let pushed: Vec<bool> = [&first, &first, &second, &first, &second]
        .into_iter()
        .map(|block| push_distinct(&mut blocks, block))
        .collect();
    assert_eq!(pushed, vec![true, false, true, false, false]);
    assert_eq!(blocks.len(), 2);
}

/// Sets `slot` of file metadata block `block_index` to `value`, as a metadata set does.
async fn set_file_metadata(
    state: &State,
    repository: &Arc<RepositoryContext>,
    block_index: usize,
    slot: usize,
    value: Hash,
) {
    let block = state
        .block_file_metadata(repository.clone(), block_index)
        .await
        .expect("file metadata block");
    let dirtied = {
        let mut writer = block.write();
        writer.node(slot).metadata = value;
        writer.mark_dirty()
    };
    if dirtied {
        state.block_file_metadata_modified(block, block_index);
    }
    state.mark_dirty();
}

async fn file_metadata(
    state: &State,
    repository: &Arc<RepositoryContext>,
    block_index: usize,
    slot: usize,
) -> Hash {
    let block = state
        .block_file_metadata(repository.clone(), block_index)
        .await
        .expect("file metadata block");
    block.read().node(slot).metadata
}

/// A State that serialized a file metadata block list reads that list for a block added
/// after it, never the list it was loaded with.
#[tokio::test]
async fn a_block_added_after_a_serialize_reads_the_serialized_file_metadata_list() {
    let repository = null_repository().await;
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let (old, new) = (Hash::from([1u8; 32]), Hash::from([2u8; 32]));
    let first = State::new();
    set_file_metadata(&first, &repository, 0, 1, old).await;
    let loaded = first
        .serialize(repository.clone(), &token)
        .await
        .expect("the first State serializes");

    let state = State::deserialize(repository.clone(), loaded)
        .await
        .expect("the State loads");
    assert_eq!(file_metadata(&state, &repository, 0, 1).await, old);
    set_file_metadata(&state, &repository, 0, 1, new).await;
    state
        .serialize(repository.clone(), &token)
        .await
        .expect("the State serializes its edit");

    state
        .block(repository.clone(), 0)
        .await
        .expect("the first node block");
    state.allocate_fresh_block().expect("a second node block");
    state
        .block_file_metadata(repository.clone(), 1)
        .await
        .expect("the second block's file metadata");
    assert_eq!(
        file_metadata(&state, &repository, 0, 1).await,
        new,
        "the first block reads what the last serialize wrote"
    );
}

/// A State caching its records and file metadata blocks, on a context whose remote cannot be
/// connected to, succeeds without trying to connect where the local store holds every one.
#[tokio::test]
async fn caching_the_file_metadata_held_locally_needs_no_remote() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores");
            let writer = Arc::new(RepositoryContext::new_null_context(
                immutable.clone(),
                mutable.clone(),
                allow_all_repositories(),
            ));
            let written = State::new();
            set_file_metadata(&written, &writer, 0, 1, Hash::from([3u8; 32])).await;
            let signature = written
                .serialize(
                    writer.clone(),
                    &RepositoryWriteToken::in_memory(&InMemoryMarker),
                )
                .await
                .expect("the State serializes");

            let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let unreachable = crate::immutable::serving::counted_connect(
                &connects,
                Err(lore_transport::ProtocolError::from(Disconnected)),
            );
            let repository = Arc::new(RepositoryContext::new_with_state(
                None,
                immutable,
                mutable,
                writer.id,
                InstanceId::default(),
                lore_revision::repository::RemoteState::Pending(unreachable),
                Arc::default(),
                None,
            ));
            let state = State::deserialize(repository.clone(), signature)
                .await
                .expect("the State loads");

            let cached = state.cache_fragments(repository.clone(), true).await;

            assert!(cached.is_ok(), "got {cached:?}");
            assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 0);
        })
        .await;
}

/// A store over `backing`'s holding nothing yet, and a repository reading through it.
pub(crate) async fn holding_repository(
    backing: &Arc<RepositoryContext>,
) -> (Arc<HoldingStore>, Arc<RepositoryContext>) {
    let (store, repository) = holding_context(backing).await;
    (store, Arc::new(repository))
}

/// `written` saved, then read back through a [`HoldingStore`] with block 0 in memory: the store,
/// the repository reading through it, the State, block 0, and the stored hash of block 1.
pub(crate) async fn read_back_holding(
    written: &Arc<State>,
    backing: &Arc<RepositoryContext>,
) -> (
    Arc<HoldingStore>,
    Arc<RepositoryContext>,
    Arc<State>,
    Arc<NodeBlock>,
    Hash,
) {
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let stored = written
        .serialize(backing.clone(), &token)
        .await
        .expect("the State serializes");
    let (store, repository) = holding_repository(backing).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let addresses = state
        .node_block_address_list(repository.clone())
        .await
        .expect("the address list");
    let block_0 = state.block(repository.clone(), 0).await.expect("block 0");
    let block_1 = addresses.as_type_slice::<Hash>()[1];
    (store, repository, state, block_0, block_1)
}

/// [`holding_repository`], its local reads telling a failed read apart from a miss
/// ([`RepositoryContext::strict_local_reads`]).
async fn strict_holding_repository(
    backing: &Arc<RepositoryContext>,
) -> (Arc<HoldingStore>, Arc<RepositoryContext>) {
    let (store, repository) = holding_context(backing).await;
    (store, Arc::new(repository.strict_local_reads()))
}

/// A store over `backing`'s holding nothing yet, and a context reading through it.
async fn holding_context(
    backing: &Arc<RepositoryContext>,
) -> (Arc<HoldingStore>, RepositoryContext) {
    holding_context_over(backing.immutable_store()).await
}

/// [`holding_context`] over the store `inner`.
async fn holding_context_over(
    inner: Arc<dyn lore_storage::ImmutableStore>,
) -> (Arc<HoldingStore>, RepositoryContext) {
    let store = HoldingStore::over(inner);
    let mutable = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        store.clone(),
    )
    .await
    .expect("in-memory mutable store");
    let repository =
        RepositoryContext::new_null_context(store.clone(), mutable, allow_all_repositories());
    (store, repository)
}

/// Tasks that need the names of one block at once read them once, a listing's among them: each that
/// needs them while another reads them waits for that read, and reads nothing itself.
#[tokio::test]
async fn tasks_that_read_a_block_s_names_at_once_read_them_once() {
    let backing = null_repository().await;
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let written = State::new();
            let node = crate::helper::in_memory::add(
                &written,
                backing.clone(),
                ROOT_NODE,
                crate::helper::in_memory::file("f.txt"),
                "f.txt",
            )
            .await;
            let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
            let stored = written
                .serialize(backing.clone(), &token)
                .await
                .expect("the State serializes");
            let (store, repository) = holding_repository(&backing).await;
            let state = State::deserialize(repository.clone(), stored)
                .await
                .expect("the State loads");
            let block = state.block(repository.clone(), 0).await.expect("block 0");
            store.hold(block.name_table_hash());
            let before = store.gets();

            let mut first = std::pin::pin!(state.node_name_clone(repository.clone(), node));
            let mut second = std::pin::pin!(state.node_name_clone(repository.clone(), node));
            let listing = state.load_children_with_nametables(repository.clone(), ROOT_NODE);
            let mut listing = std::pin::pin!(listing);
            let reads = async {
                while store.gets() == before {
                    assert!(futures::poll!(&mut first).is_pending());
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), reads)
                .await
                .expect("the first task reads the names");
            for _ in 0..8 {
                assert!(futures::poll!(&mut second).is_pending());
                assert!(futures::poll!(&mut listing).is_pending());
                tokio::task::yield_now().await;
            }
            store.release();
            let (first, second, listing) = tokio::join!(first, second, listing);
            assert_eq!(first.expect("the name reads"), "f.txt");
            assert_eq!(second.expect("the name reads"), "f.txt");
            assert_eq!(listing.expect("the children load").len(), 1);
            assert_eq!(store.gets() - before, 1);
        })
        .await;
}

/// A read of a block's names that fails fails the task that made it alone: one that waited for it reads
/// them again.
#[tokio::test]
async fn a_failed_read_of_a_block_s_names_is_made_again_by_a_task_that_waited() {
    with_repository(|backing| async move {
        let written = State::new();
        let node = add(&written, &backing, ROOT_NODE, file("f.txt"), "f.txt").await;
        let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
        let stored = written.serialize(backing.clone(), &token).await;
        let stored = stored.expect("the State serializes");
        let plain = State::deserialize(backing.clone(), stored).await;
        let plain = plain.expect("the State loads");
        let names = plain.block(backing.clone(), 0).await.expect("block 0");
        let names = names.name_table_hash();
        let fails = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = fails.clone();
        let faulty = lore_storage::test_util::HookedImmutableStore::wrap(
            backing.immutable_store(),
            move |_, _, address: Address| {
                if address.hash == names && failing.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(lore_base::error::Disconnected.into());
                }
                Ok(())
            },
        );
        let (store, repository) = holding_context_over(faulty).await;
        let repository = Arc::new(repository.strict_local_reads());
        let state = State::deserialize(repository.clone(), stored).await;
        let state = state.expect("the State loads");
        state.block(repository.clone(), 0).await.expect("block 0");
        store.hold(names);
        let mut first = std::pin::pin!(state.node_name_clone(repository.clone(), node));
        let mut second = std::pin::pin!(state.node_name_clone(repository.clone(), node));
        for _ in 0..8 {
            assert!(futures::poll!(&mut first).is_pending());
            assert!(futures::poll!(&mut second).is_pending());
            tokio::task::yield_now().await;
        }
        store.release();
        assert!(first.await.is_err_and(|error| error.is_disconnected()));
        fails.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(second.await.expect("the name reads"), "f.txt");
    })
    .await;
}

/// The path of a node below a directory whose parent is below it, as a stored tree can hold one, ends:
/// no lookup reaches the node, and its path is refused.
#[tokio::test]
async fn the_path_of_a_node_below_a_loop_ends() {
    with_repository(|repository| async move {
        let state = State::new();
        let outer = add(&state, &repository, ROOT_NODE, directory("A"), "A").await;
        let inner = add(&state, &repository, outer, directory("B"), "B").await;
        let node = add(&state, &repository, inner, file("f.txt"), "f.txt").await;
        let live = state.live_node_path(repository.clone(), node).await;
        assert_eq!(live.expect("the path reads").as_deref(), Some("A/B/f.txt"));
        let block = state
            .block(repository.clone(), NodeBlock::index(outer))
            .await;
        let block = block.expect("the block is in memory");
        block.write_for_tests().node(Node::index(outer)).parent = inner;
        let paths = async {
            (
                state.live_node_path(repository.clone(), node).await,
                state.node_path(repository.clone(), node).await,
            )
        };
        let (live, refused) = tokio::time::timeout(std::time::Duration::from_secs(10), paths)
            .await
            .expect("both paths end");
        assert_eq!(live.expect("the loop is no failure"), None);
        assert!(refused.is_err_and(|error| error.is_invalid_node_hierarchy()));
    })
    .await;
}

/// The path of a node a lookup can reach stops at a cancel of its call before it goes to the next
/// directory above the node, and before it reads the next name.
#[tokio::test]
async fn the_live_path_of_a_node_stops_once_its_call_is_cancelled() {
    use lore_base::cancellation::test_util;
    with_repository(|repository| async move {
        let state = State::new();
        let mut node = ROOT_NODE;
        for name in ["A", "B", "C"] {
            node = add(&state, &repository, node, directory(name), name).await;
        }
        let stopped_at = async |check: usize| {
            let call = lore_revision::runtime::Cancellation::new();
            let sweep = test_util::start_sweep(&call, check);
            let path = LORE_CONTEXT
                .scope(
                    crate::helper::cancellable_test_execution(call),
                    state.live_node_path(repository.clone(), node),
                )
                .await;
            test_util::end_sweep(&sweep);
            (path, sweep.sites().len())
        };
        let (path, checks) = stopped_at(0).await;
        assert_eq!(path.expect("the path reads").as_deref(), Some("A/B/C"));
        assert!(checks >= 2 * 3, "{checks} checks for three nodes and names");
        for check in 1..=checks {
            let (path, made) = stopped_at(check).await;
            assert!(path.is_err_and(|error| error.is_cancelled()));
            assert_eq!(made, check, "the walk goes on after check {check}");
        }
    })
    .await;
}

/// The blocks a State keeps in memory are counted past the limit on those it keeps for reuse, where it
/// registers each it loads for its next save, as it does where it hashes the names anew.
#[tokio::test]
async fn the_blocks_a_state_keeps_are_counted_past_its_cache() {
    with_repository(|repository| async move {
        let written = State::new();
        fill(&written, &repository, ROOT_NODE, 3).await;
        let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
        let stored = written
            .serialize(repository.clone(), &token)
            .await
            .expect("the State serializes");
        for (rehashes, kept) in [(false, 1), (true, 4)] {
            let state = State::deserialize(repository.clone(), stored)
                .await
                .expect("the State loads");
            state.set_block_cache_limit_for_tests(1);
            if rehashes {
                state.force_rehash_names();
            }
            for index in 0..4 {
                state
                    .block(repository.clone(), index)
                    .await
                    .expect("a block");
            }
            assert_eq!(state.kept_block_count(), kept);
        }
    })
    .await;
}

/// Loading a node block of a State whose tree records file metadata leaves no task holding
/// the repository: once the State is dropped, the caller holds the only reference, even
/// while the store holds every read of the file metadata.
#[tokio::test]
async fn loading_a_node_block_leaves_no_task_holding_the_repository() {
    let backing = null_repository().await;
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let first = State::new();
    add_dirty_node(&first, backing.clone(), ROOT_NODE, "a.txt", NodeFlags::File).await;
    set_file_metadata(&first, &backing, 0, 1, Hash::from([1u8; 32])).await;
    let stored = first
        .serialize(backing.clone(), &token)
        .await
        .expect("the State serializes");

    let (store, repository) = holding_repository(&backing).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let tree = state.tree(repository.clone()).await.expect("the tree");
    assert!(
        !tree.hash_file_metadata.is_zero(),
        "the tree records file metadata"
    );
    store.hold(tree.hash_file_metadata);
    state
        .block(repository.clone(), 0)
        .await
        .expect("the node block");
    drop(state);
    let holders = Arc::strong_count(&repository);
    store.release();
    assert_eq!(
        holders, 1,
        "a task the block load started holds the repository"
    );
}

/// A save whose read of the node block address list fails answers that failure once the block
/// write it started has run: the write reads the block's name table, which a block loaded alone
/// lacks.
#[tokio::test]
async fn a_save_whose_address_list_read_fails_joins_its_block_writes() {
    let backing = null_repository().await;
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let first = State::new();
    add_dirty_node(&first, backing.clone(), ROOT_NODE, "a.txt", NodeFlags::File).await;
    let stored = first
        .serialize(backing.clone(), &token)
        .await
        .expect("the State serializes");

    let (store, repository) = holding_repository(&backing).await;
    let loader = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let block = loader.block(repository.clone(), 0).await.expect("block 0");
    assert!(
        !block.is_nametable_deserialized(),
        "a block loaded alone lacks its name table"
    );
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let tree = state.tree(repository.clone()).await.expect("the tree");
    store.refuse(tree.hash_node);
    state.block_modified_for_tests(block.clone(), 0);

    let failed = state
        .serialize(repository.clone(), &token)
        .await
        .expect_err("the address list read fails");

    assert!(
        failed.is_address_not_found(),
        "the address list read's answer: {failed}"
    );
    assert!(
        block.is_nametable_deserialized(),
        "the block write ran before the save answered"
    );
}

/// The output of `read`, and the gets of `store` it made where no store of content in `address`'s
/// bucket of [`lore_storage::write::stores_landed`] landed while it ran. A read that misses probes
/// the store again where one may have landed, by any store in the process, so only where none did
/// does the count follow from the read alone.
async fn gets_with_no_store_landing<T>(
    store: &HoldingStore,
    address: Address,
    read: impl std::future::Future<Output = T>,
) -> (T, Option<usize>) {
    let landed = lore_storage::write::stores_landed(address);
    let gets = store.gets();
    let output = read.await;
    let made = store.gets() - gets;
    let none_landed = lore_storage::write::stores_landed(address) == landed;
    (output, none_landed.then_some(made))
}

/// A node block read the store answers as missing, however many times the read asks it, fails
/// with the store's answer, asking the store once where no store may have landed meanwhile, and a
/// read made once the store answers reads the block.
#[tokio::test]
async fn a_node_block_read_the_store_fails_fails_with_the_stores_answer() {
    let backing = null_repository().await;
    let address = NodeBlockData::new_from_heap_zeroed()
        .write_to_immutable(
            backing.clone(),
            Context::default(),
            lore_storage::options::WriteOptions::default(),
        )
        .await
        .expect("the block writes");
    let (store, repository) = holding_repository(&backing).await;
    store.refuse(address.hash);

    let state = State::new();
    let (read, gets) = gets_with_no_store_landing(
        &store,
        address,
        NodeBlock::deserialize(repository.clone(), &state, address),
    )
    .await;
    let failed = read.map(|_| ()).expect_err("the store fails the read");
    assert!(
        failed.is_address_not_found(),
        "the store's answer: {failed}"
    );
    if let Some(gets) = gets {
        assert_eq!(
            gets, 1,
            "a miss reads no older format and asks the store once"
        );
    }
    store.answer(address.hash);
    NodeBlock::deserialize(repository, &state, address)
        .await
        .expect("the block reads once the store answers");
}

/// A node block read the store fails as internal, through reads that report a failed local read,
/// fails with the store's error, asking it once in the current format and once in the smaller one
/// where no store may have landed meanwhile, and a read made once the store answers reads the
/// block.
#[tokio::test]
async fn a_node_block_read_the_store_fails_as_internal_fails_with_the_stores_error() {
    let backing = null_repository().await;
    let address = NodeBlockData::new_from_heap_zeroed()
        .write_to_immutable(
            backing.clone(),
            Context::default(),
            lore_storage::options::WriteOptions::default(),
        )
        .await
        .expect("the block writes");
    let (store, repository) = strict_holding_repository(&backing).await;
    let failure = lore_storage::StoreError::internal("a read the test fails");
    store.fail(address.hash, failure);

    let state = State::new();
    let (read, gets) = gets_with_no_store_landing(
        &store,
        address,
        NodeBlock::deserialize(repository.clone(), &state, address),
    )
    .await;
    let failed = read.map(|_| ()).expect_err("the store fails the read");
    assert!(failed.is_internal(), "the store's error: {failed}");
    if let Some(gets) = gets {
        assert_eq!(
            gets, 2,
            "the strict read asks the store once in the current format, then once in the smaller"
        );
    }
    store.answer(address.hash);
    NodeBlock::deserialize(repository, &state, address)
        .await
        .expect("the block reads once the store answers");
}

/// A collection of the name tables of node blocks takes a V2-format block's, read in its own
/// format.
#[tokio::test]
async fn a_name_table_collection_takes_a_v2_blocks_name_table() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository = null_repository().await;
            let mut block = NodeBlockDataV2::new_from_heap_zeroed();
            block.name_table = Hash::from([7u8; 32]);
            let address = block
                .write_to_immutable(
                    repository.clone(),
                    Context::default(),
                    lore_storage::options::WriteOptions::default(),
                )
                .await
                .expect("the block writes");

            let collected = collect_name_fragments(repository, vec![address])
                .await
                .expect("the collection reads the block");
            assert_eq!(collected, [Address::zero_context_hash(block.name_table)]);
        })
        .await;
}

/// A collection of the name tables of node blocks whose block read the store fails, through reads
/// that report a failed local read, fails with the store's error, asking the store once and reading
/// no older format where no store may have landed meanwhile, and a collection made once the store
/// answers reads the block.
#[tokio::test]
async fn a_name_table_collection_the_store_fails_fails_with_the_stores_error() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let backing = null_repository().await;
            let address = NodeBlockData::new_from_heap_zeroed()
                .write_to_immutable(
                    backing.clone(),
                    Context::default(),
                    lore_storage::options::WriteOptions::default(),
                )
                .await
                .expect("the block writes");
            let (store, repository) = strict_holding_repository(&backing).await;
            let failure = lore_storage::StoreError::from(lore_base::error::Disconnected);
            store.fail(address.hash, failure);

            let (read, gets) = gets_with_no_store_landing(
                &store,
                address,
                collect_name_fragments(repository.clone(), vec![address]),
            )
            .await;
            let failed = read.expect_err("the store fails the read");
            assert!(failed.is_disconnected(), "the store's error: {failed}");
            if let Some(gets) = gets {
                assert_eq!(
                    gets, 1,
                    "the strict read asks the store once, then gives up"
                );
            }
            store.answer(address.hash);
            collect_name_fragments(repository, vec![address])
                .await
                .expect("the block reads once the store answers");
        })
        .await;
}

/// Content a byte short of a node block, the size of no block format, fails as the read in the
/// current format fails it, not as the read in the smaller format refuses it.
#[tokio::test]
async fn content_of_no_node_block_format_fails_as_the_current_format_reads_it() {
    let repository = null_repository().await;
    let address = lore_revision::immutable::write(
        repository.clone(),
        Context::default(),
        Bytes::from(vec![0u8; size_of::<NodeBlockData>() - 1]),
        lore_storage::options::WriteOptions::default(),
    )
    .await
    .expect("the content writes");

    let failed = NodeBlock::deserialize(repository, &State::new(), address)
        .await
        .map(|_| ())
        .expect_err("no block format reads it");
    assert!(
        failed.is_internal(),
        "the current format's failure: {failed}"
    );
}

/// Files under `fill/` in [`stored_with_free_slots`], running past the first node block.
const FILL_NODES: usize = 600;

/// A stored revision of two node blocks, recording file metadata for both: the root holds
/// `a.txt` and `fill/` in the first block, and `fill/` holds [`FILL_NODES`] files running into
/// the second, where the tree's unused chain starts, with free slots.
async fn stored_with_free_slots(repository: &Arc<RepositoryContext>) -> Hash {
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let state = State::new();
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "a.txt",
        NodeFlags::File,
    )
    .await;
    let fill = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "fill",
        NodeFlags::NoFlags,
    )
    .await;
    for index in 0..FILL_NODES {
        let name = format!("f{index}");
        add_dirty_node(&state, repository.clone(), fill, &name, NodeFlags::File).await;
    }
    for block_index in 0..2 {
        set_file_metadata(&state, repository, block_index, 1, Hash::from([1u8; 32])).await;
    }
    state
        .serialize(repository.clone(), &token)
        .await
        .expect("the State serializes")
}

/// A State with no node block in memory puts a fresh block past the tree's blocks, its block
/// count grows by one rather than shrinking to the fresh block's, and serializing it keeps the
/// blocks it never loaded.
#[tokio::test]
async fn a_fresh_block_of_a_state_with_no_block_in_memory_goes_past_the_trees_blocks() {
    let repository = null_repository().await;
    let stored = stored_with_free_slots(&repository).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let tree = state.tree(repository.clone()).await.expect("the tree");
    let count = state.block_count();
    assert_eq!(count, tree.block_count as usize);
    assert_eq!(count, 2, "the tree holds two blocks");

    let (index, block) = state.allocate_fresh_block().expect("a fresh block");
    assert_eq!(index, count, "the fresh block goes past the tree's blocks");
    assert_eq!(
        state.block_count(),
        count + 1,
        "the block count grows by one"
    );
    assert!(
        state
            .resident_block(index)
            .is_some_and(|resident| Arc::ptr_eq(&resident, &block)),
        "the fresh block is found at its index"
    );

    state.mark_dirty();
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let reserialized = state
        .serialize(repository.clone(), &token)
        .await
        .expect("the State serializes");
    let reloaded = State::deserialize(repository.clone(), reserialized)
        .await
        .expect("the State reloads");
    let fill = reloaded
        .find_subnode(repository.clone(), ROOT_NODE, hash::hash_string("fill"))
        .await
        .expect("the root still holds fill");
    assert_eq!(
        reloaded
            .node_children(repository, fill)
            .await
            .expect("fill's children")
            .len(),
        FILL_NODES,
        "fill still holds its files"
    );
}

/// A State taking new nodes from fresh blocks gives an attach a slot in a block past the
/// stored tree's, reading nothing from the store, though the stored unused chain starts at a
/// block with free slots, and that block, the last, is in memory without its name table or
/// file metadata.
#[tokio::test]
async fn an_attach_on_a_state_taking_fresh_blocks_reads_nothing_from_the_store() {
    let backing = null_repository().await;
    let stored = stored_with_free_slots(&backing).await;
    let (store, repository) = holding_repository(&backing).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let tree = state.tree(repository.clone()).await.expect("the tree");
    assert_eq!(
        tree.block_unused_first, 1,
        "the chain starts at the last block"
    );
    state
        .take_new_nodes_from_fresh_blocks(repository.clone())
        .await
        .expect("the State takes fresh blocks");
    state
        .block_with_nametable(repository.clone(), 0)
        .await
        .expect("the root's block");
    let _last = state
        .block(repository.clone(), 1)
        .await
        .expect("the last stored block");

    let reads = store.gets();
    assert!(
        state.attach_slot_resident(),
        "the slot needs nothing from the store"
    );
    let attached = state
        .node_attach(
            repository.clone(),
            ROOT_NODE,
            dirty_node("new.txt", NodeFlags::File),
            "new.txt",
        )
        .await
        .expect("the attach");
    assert_eq!(
        store.gets(),
        reads,
        "the attach read nothing from the store"
    );
    let AttachOutcome::Attached(node_id) = attached else {
        panic!("the name is free: {attached:?}");
    };
    assert_eq!(NodeBlock::index(node_id), 2, "the node takes a fresh block");
}

/// On a State taking new nodes from fresh blocks, a node detached from a stored block and a
/// node then attached under its name leave the directory holding the name once, as the new
/// node, in a fresh block; the detached node stays discarded.
#[tokio::test]
async fn an_attach_after_a_detach_in_a_stored_block_holds_the_name_once() {
    let repository = null_repository().await;
    let stored = stored_with_free_slots(&repository).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    state
        .take_new_nodes_from_fresh_blocks(repository.clone())
        .await
        .expect("the State takes fresh blocks");
    let name_hash = lore_storage::hash::hash_string("a.txt");
    let old = state
        .find_subnode(repository.clone(), ROOT_NODE, name_hash)
        .await
        .expect("a.txt");
    state
        .node_detach(
            repository.clone(),
            old,
            lore_revision::state::Detach::Always,
        )
        .await
        .expect("the detach");

    let attached = state
        .node_attach(
            repository.clone(),
            ROOT_NODE,
            dirty_node("a.txt", NodeFlags::File),
            "a.txt",
        )
        .await
        .expect("the attach");
    let AttachOutcome::Attached(new) = attached else {
        panic!("the detached name is free: {attached:?}");
    };
    assert_eq!(NodeBlock::index(new), 2, "the node takes a fresh block");
    assert_eq!(
        state
            .find_subnode(repository.clone(), ROOT_NODE, name_hash)
            .await
            .expect("a.txt again"),
        new
    );
    let children = state
        .node_children(repository.clone(), ROOT_NODE)
        .await
        .expect("the root's children");
    assert!(children.contains(&new) && !children.contains(&old));
    assert_eq!(children.len(), 2, "a.txt and fill/");
    assert!(
        state
            .node(repository.clone(), old)
            .await
            .expect("the detached slot")
            .is_discarded()
    );
}

/// On a State taking new nodes from fresh blocks, the attach after the one that takes a fresh
/// block's last slot needs nothing from the store either: the full block leaves the chain and
/// the slot comes from the next fresh block.
#[tokio::test]
async fn an_attach_past_a_full_fresh_block_reads_nothing_from_the_store() {
    let backing = null_repository().await;
    let stored = stored_with_free_slots(&backing).await;
    let (store, repository) = holding_repository(&backing).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    state
        .take_new_nodes_from_fresh_blocks(repository.clone())
        .await
        .expect("the State takes fresh blocks");
    state
        .block_with_nametable(repository.clone(), 0)
        .await
        .expect("the root's block");
    let attach = async |name: &str| {
        state
            .node_attach_resident(
                repository.clone(),
                ROOT_NODE,
                dirty_node(name, NodeFlags::File),
                name,
                None,
            )
            .await
            .expect("the attach")
    };
    for index in 0..BLOCK_NODE_COUNT {
        let name = format!("n{index}");
        let attached = attach(&name).await;
        assert!(
            matches!(attached, Some(AttachOutcome::Attached(node)) if NodeBlock::index(node) == 2),
            "{name} fills the first fresh block: {attached:?}"
        );
    }

    let reads = store.gets();
    assert!(
        state.attach_slot_resident(),
        "the slot past the full fresh block needs nothing from the store"
    );
    let attached = attach("past").await;
    assert_eq!(
        store.gets(),
        reads,
        "the attach read nothing from the store"
    );
    assert!(
        matches!(attached, Some(AttachOutcome::Attached(node)) if NodeBlock::index(node) == 3),
        "the node takes the next fresh block: {attached:?}"
    );
}

/// A find by name through blocks in memory only reads nothing from the store: it answers `None`
/// where the parent's block or the chain's runs into one not in memory, and otherwise answers as
/// a find reading blocks does, a detached directory's included.
#[tokio::test]
async fn a_find_through_blocks_in_memory_reads_nothing_from_the_store() {
    let backing = null_repository().await;
    let stored = stored_with_free_slots(&backing).await;
    let (store, repository) = holding_repository(&backing).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    let _root = state
        .block(repository.clone(), 0)
        .await
        .expect("the root's block");
    let fill = state
        .find_subnode(repository.clone(), ROOT_NODE, hash::hash_string("fill"))
        .await
        .expect("fill");
    assert!(
        state.resident_block(1).is_none(),
        "fill's newest files lie in a block not in memory"
    );

    let reads = store.gets();
    assert_eq!(
        state
            .find_subnode_resident(ROOT_NODE, hash::hash_string("fill"))
            .expect("the find"),
        Some(fill)
    );
    assert!(
        state
            .find_subnode_resident(ROOT_NODE, hash::hash_string("missing"))
            .is_err_and(|error| error.is_node_not_found())
    );
    assert_eq!(
        state
            .find_subnode_resident(fill, hash::hash_string("f0"))
            .expect("the find"),
        None,
        "the chain runs into a block not in memory"
    );
    assert_eq!(
        state
            .find_subnode_resident(BLOCK_NODE_COUNT as NodeID, hash::hash_string("f0"))
            .expect("the find"),
        None,
        "the parent's own block is not in memory"
    );
    assert_eq!(store.gets(), reads, "the finds read nothing from the store");

    let _last = state
        .block(repository.clone(), 1)
        .await
        .expect("the last block");
    let reads = store.gets();
    let f0 = state
        .find_subnode_resident(fill, hash::hash_string("f0"))
        .expect("the find");
    assert_eq!(
        f0,
        Some(
            state
                .find_subnode(repository.clone(), fill, hash::hash_string("f0"))
                .await
                .expect("f0")
        )
    );
    assert!(
        state
            .find_subnode_resident(fill, hash::hash_string("missing"))
            .is_err_and(|error| error.is_node_not_found())
    );
    assert!(
        state
            .find_subnode_resident(f0.expect("f0"), hash::hash_string("x"))
            .is_err_and(|error| error.is_node_not_found()),
        "a file holds no names"
    );
    assert_eq!(store.gets(), reads, "the finds read nothing from the store");

    state
        .node_detach(repository.clone(), fill, Detach::Always)
        .await
        .expect("detach fill");
    let reads = store.gets();
    let resident = state
        .find_subnode_resident(fill, hash::hash_string("f0"))
        .map_err(|error| error.is_node_not_found());
    assert_eq!(store.gets(), reads, "the find read nothing from the store");
    let read = state
        .find_subnode(repository.clone(), fill, hash::hash_string("f0"))
        .await
        .map(Some)
        .map_err(|error| error.is_node_not_found());
    assert_eq!(
        resident, read,
        "a detached directory reads as a find reading blocks reads it"
    );
}

/// A find through blocks in memory counts the chain steps it takes, as a find reading blocks
/// does: `b`, at the head of `dir`'s chain, then `a`.
#[tokio::test]
async fn a_find_through_blocks_in_memory_counts_its_steps() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let a = add_directory(&state, &repository, dir, "a").await;
    add_directory(&state, &repository, dir, "b").await;
    let before = counted_steps();
    let found = state
        .find_subnode_resident(dir, hash::hash_string("a"))
        .expect("the find");
    assert_eq!(found, Some(a));
    assert_eq!(
        step_counting::thread_chain_steps() - before,
        2,
        "the find counted 'b' and 'a'"
    );
}

/// `find`'s answer, with the allocations it makes on this thread.
async fn counting_allocations<T>(find: impl std::future::Future<Output = T>) -> (T, u64) {
    let _counting = lore_base::allocator::count_allocations();
    let before = lore_base::allocator::thread_allocation_count();
    let answer = find.await;
    (
        answer,
        lore_base::allocator::thread_allocation_count() - before,
    )
}

/// [`State::find_live_subnode_if_present`] answers `None`, allocating nothing, where
/// [`State::find_live_subnode`] answers `NodeNotFound`: a name the directory does not hold, and a
/// name below a file. It answers a name the directory holds as that does.
#[tokio::test]
async fn a_live_find_answers_an_absent_name_without_allocating() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let f = add(&state, &repository, dir, file("f"), "f").await;
        for (parent, name) in [(dir, "missing"), (f, "x")] {
            let name_hash = hash::hash_string(name);
            assert!(
                state
                    .find_live_subnode(repository.clone(), parent, name_hash)
                    .await
                    .is_err_and(|error| error.is_node_not_found()),
                "{name}: the find answers NodeNotFound"
            );
            let (found, allocations) = counting_allocations(state.find_live_subnode_if_present(
                repository.clone(),
                parent,
                name_hash,
            ))
            .await;
            assert_eq!(
                (found.expect("the find"), allocations),
                (None, 0),
                "{name}: (answer, allocations)"
            );
        }
        assert_eq!(
            state
                .find_live_subnode_if_present(repository.clone(), dir, hash::hash_string("f"))
                .await
                .expect("the find"),
            Some((f, false))
        );
    })
    .await;
}

/// Serializing a State that takes new nodes from fresh blocks panics in a debug build.
#[cfg(debug_assertions)]
#[tokio::test]
async fn serializing_a_state_taking_fresh_blocks_panics() {
    let repository = null_repository().await;
    let stored = stored_with_free_slots(&repository).await;
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("the State loads");
    state
        .take_new_nodes_from_fresh_blocks(repository.clone())
        .await
        .expect("the State takes fresh blocks");
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "new.txt",
        NodeFlags::File,
    )
    .await;
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let serialized = AssertUnwindSafe(state.serialize(repository, &token))
        .catch_unwind()
        .await;
    assert!(serialized.is_err(), "the serialize panics");
}

/// A repository with a working tree, so a file on disk can be measured against a node.
async fn working_tree_repository(path: &std::path::Path) -> Arc<RepositoryContext> {
    let immutable_store = lore_storage::local::immutable_store::create(
        None::<&str>,
        lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
        false,
        lore_storage::ImmutableStoreSettings::default(),
    )
    .await
    .expect("in-memory immutable store");
    let mutable_store = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        immutable_store.clone(),
    )
    .await
    .expect("in-memory mutable store");

    // Built with the path rather than assigned one afterwards, so the filesystem provider is
    // rooted where the working tree is.
    use crate::helper::RepositoryContextCreationArgsExt;
    Arc::new(RepositoryContext::new(
        crate::helper::default_repository_creation_args(immutable_store, mutable_store)
            .with_path(path),
    ))
}

fn pseudo_random_bytes(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 11) as u8)
        .collect()
}

fn content_node(content: &[u8]) -> Node {
    let mut node = Node::new_zeroed();
    node.address = Address::zero_context_hash(Hash::hash_buffer(content));
    node.size = content.len() as u64;
    node
}

/// A file written into the working tree, and the path it is known by.
async fn write_working_file(
    repository: &Arc<RepositoryContext>,
    name: &str,
    content: &[u8],
) -> RelativePath {
    let path = lore_revision::util::path::RelativePathBuf::new().push_and_freeze(name);
    lore_io::IoDriver::global()
        .write_file_bytes(
            path.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
            bytes::Bytes::copy_from_slice(content),
            false,
        )
        .await
        .expect("write working file");
    path
}

/// An operation on the repository's own filesystem, which is what every caller compares
/// through.
async fn working_operation(repository: &RepositoryContext) -> Arc<InstanceWriteOperationImpl> {
    repository
        .file_system()
        .begin_operation()
        .await
        .expect("beginning an operation")
}

/// What one comparison established answers the next, which is what spares a file measured
/// against several addresses being read once for each.
///
/// The file is removed between the two: a comparison that reached the working tree again
/// would find nothing there and report it unreadable.
#[tokio::test]
async fn what_one_comparison_established_answers_the_next() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(4 * 1024);
    let path = write_working_file(&repository, "established.bin", &content).await;
    let operation = working_operation(&repository).await;
    let established = lore_storage::ContentHashes::default();

    let mut first = content_node(&content);
    first.address = Address::zero_context_hash(Hash::hash_buffer(b"one address"));
    assert!(matches!(
        file_matches_node(
            repository.clone(),
            &first,
            first.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error"),
        NodeComparison::Differs
    ));

    lore_io::IoDriver::global()
        .remove_file(
            path.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
        )
        .await
        .expect("remove working file");

    let mut second = content_node(&content);
    second.address = Address::zero_context_hash(Hash::hash_buffer(b"another address"));
    assert!(matches!(
        file_matches_node(
            repository,
            &second,
            second.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("an established comparison reads nothing"),
        NodeComparison::Differs
    ));
}

/// A comparison of a cancelled call that chunks the file to hash it, as one above the minimum
/// fragment size whose stored object cannot be read does, fails as cancelled.
#[tokio::test]
async fn a_cancelled_comparison_that_chunks_the_file_fails_as_cancelled() {
    let dir = lore_base::test_util::TempDir::new("lore-state-cancelled-comparison-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(2 * lore_storage::FRAGMENT_SIZE_MINIMUM);
    let path = write_working_file(&repository, "hashed.bin", &content).await;
    let operation = working_operation(&repository).await;
    let mut node = content_node(&content);
    node.address = Address::zero_context_hash(Hash::hash_buffer(b"an address nothing stores"));

    let cancellation = lore_revision::runtime::Cancellation::new();
    cancellation.cancel();
    let err = LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(cancellation),
            file_matches_node(
                repository.clone(),
                &node,
                node.size,
                0,
                &path,
                &operation,
                &lore_storage::ContentHashes::default(),
            ),
        )
        .await
        .expect_err("a cancelled comparison that chunks the file answers nothing");
    assert!(err.is_cancelled(), "{err:?}");
}

/// A file written right after [`time_before_next_write`] carries a later time, so a time recorded
/// for content served from elsewhere never matches the file a later write puts at the path.
/// Each round can write within the millisecond the time was taken in. The probe directory is
/// in no working tree and holds nothing afterward.
#[tokio::test]
async fn a_file_written_after_the_time_before_the_next_write_carries_a_later_time() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let probe = dir.child("probe");
    let driver = lore_io::IoDriver::global();
    driver
        .create_dir_all(&probe)
        .await
        .expect("create the probe directory");
    let file = dir.path().join("written.bin");
    for round in 0..64u8 {
        let before = time_before_next_write(Some(&probe)).await;
        driver
            .write_file_bytes(&file, Bytes::copy_from_slice(&[round]), false)
            .await
            .expect("write the file");
        let written = lore_revision::util::fs::modified_millis(
            driver.stat(&file).await.expect("stat the file").modified,
        );
        assert!(
            written > before,
            "round {round}: written at {written}, recorded {before}"
        );
    }
    assert_eq!(
        std::fs::read_dir(&probe)
            .expect("list the probe directory")
            .count(),
        0,
        "the probe is removed"
    );
}

/// A file written right after [`wait_until_settled`] reports settled for the time the filesystem
/// stamped a file with carries a later time. Each round can write within the millisecond of the
/// stamp. The probe directory is in no working tree and holds nothing afterward.
///
/// The wait gives up at its limit, which a loaded machine or a clock tick longer than the limit
/// reaches, so a round waits again until the wait reports settled. No filesystem the tests run on
/// keeps a tick longer than 2 s, so a round that has not settled in 60 s is a fault.
#[tokio::test]
async fn a_file_written_after_the_wait_until_settled_carries_a_later_time() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let probe = dir.child("probe");
    let driver = lore_io::IoDriver::global();
    driver
        .create_dir_all(&probe)
        .await
        .expect("create the probe directory");
    let file = dir.path().join("written.bin");
    let written = async |round: u8| {
        driver
            .write_file_bytes(&file, Bytes::copy_from_slice(&[round]), false)
            .await
            .expect("write the file");
        lore_revision::util::fs::modified_millis(
            driver.stat(&file).await.expect("stat the file").modified,
        )
    };
    for round in 0..64u8 {
        let stamped = written(round).await;
        let mut waits = 1u32;
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !wait_until_settled(&probe, stamped).await {
                waits += 1;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("round {round}: not settled past {stamped} in 60 s"));
        let after = written(round).await;
        assert!(
            after > stamped,
            "round {round}: written at {after}, settled past {stamped} after {waits} waits"
        );
    }
    assert_eq!(
        std::fs::read_dir(&probe)
            .expect("list the probe directory")
            .count(),
        0,
        "the probe is removed"
    );
}

/// A wait the limit ends, for a time the filesystem never stamps past, lasts the whole limit,
/// reports it did not settle and leaves no probe behind. Each round can reach the limit with a
/// probe in flight, or within its last poll interval.
#[tokio::test]
async fn a_wait_that_does_not_settle_removes_its_probe() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let probe = dir.child("probe");
    lore_io::IoDriver::global()
        .create_dir_all(&probe)
        .await
        .expect("create the probe directory");
    for round in 0..64u8 {
        let began = std::time::Instant::now();
        assert!(
            !wait_until_settled(&probe, u64::MAX).await,
            "round {round}: settled past the last time"
        );
        let waited = began.elapsed();
        assert!(
            waited >= MODIFIED_TIME_SETTLE_LIMIT,
            "round {round}: gave up after {waited:?}"
        );
        assert_eq!(
            std::fs::read_dir(&probe)
                .expect("list the probe directory")
                .count(),
            0,
            "round {round}: the probe is removed"
        );
    }
}

/// A clock that moves past the recorded time only at the deadline is seen: the poll probes once
/// more once the deadline has passed, rather than giving up within its last interval. Paused
/// time puts every sleep exactly where the poll asked for it.
#[tokio::test(start_paused = true)]
async fn a_poll_sees_a_clock_that_moves_on_at_its_deadline() {
    let deadline = tokio::time::Instant::now() + MODIFIED_TIME_SETTLE_LIMIT;
    let mut probes = 0u32;
    let settled = poll_until_settled(deadline, 7, || {
        probes += 1;
        std::future::ready(Some(if tokio::time::Instant::now() >= deadline {
            8
        } else {
            7
        }))
    })
    .await;
    assert!(settled, "not settled after {probes} probes");
}

/// A poll whose deadline passed before it began still probes once, and answers what it read.
#[tokio::test(start_paused = true)]
async fn a_poll_past_its_deadline_probes_once() {
    let deadline = tokio::time::Instant::now();
    tokio::time::advance(MODIFIED_TIME_SETTLE_LIMIT).await;
    for (stamp, settled) in [(Some(8), true), (Some(7), false), (None, false)] {
        let mut probes = 0u32;
        let answered = poll_until_settled(deadline, 7, || {
            probes += 1;
            std::future::ready(stamp)
        })
        .await;
        assert_eq!((answered, probes), (settled, 1), "{stamp:?}");
    }
}

/// A directory that cannot be stamped, or none, gives the process clock.
#[tokio::test]
async fn the_time_before_the_next_write_is_the_process_clock_without_a_probe() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let missing = dir.child("missing");
    for probe in [None, Some(missing.as_path())] {
        let before = lore_revision::util::fs::modified_millis(None);
        let time = time_before_next_write(probe).await;
        let after = lore_revision::util::fs::modified_millis(None);
        assert!(
            (before..=after).contains(&time),
            "{probe:?}: {time} not in {before}..={after}"
        );
    }
}

/// A file removed under a run of comparisons reads as unreadable, not as differing.
///
/// Nothing established stands in for the file being there, so the size is measured afresh for
/// every comparison. Reported unmodified, a routine deletion does not read as local work.
#[tokio::test]
async fn a_file_removed_between_comparisons_reads_as_unreadable() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    // Above the minimum cut, so no established hash can answer on its own.
    let content = pseudo_random_bytes(100 * 1024);
    let path = write_working_file(&repository, "removed.bin", &content).await;
    let operation = working_operation(&repository).await;
    let established = lore_storage::ContentHashes::default();

    let mut first = content_node(&content);
    first.address = Address::zero_context_hash(Hash::hash_buffer(b"one address"));
    assert!(matches!(
        file_matches_node(
            repository.clone(),
            &first,
            first.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error"),
        NodeComparison::Differs
    ));

    lore_io::IoDriver::global()
        .remove_file(
            path.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
        )
        .await
        .expect("remove working file");

    let mut second = content_node(&content);
    second.address = Address::zero_context_hash(Hash::hash_buffer(b"another address"));
    assert!(matches!(
        file_matches_node(
            repository,
            &second,
            second.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("a removed file is not an error"),
        NodeComparison::Unreadable
    ));
}

/// A comparison that settles nothing has to read as modified. The address names a list
/// nothing stored, so neither the stored chunking nor a rehash can answer, and
/// overwriting a file that may hold local work is the one outcome there is no
/// recovering from.
#[tokio::test]
async fn a_comparison_that_settles_nothing_reads_as_modified() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(150 * 1024);
    let path = write_working_file(&repository, "settles-nothing.bin", &content).await;

    let mut node = content_node(&content);
    node.address = Address::zero_context_hash(Hash::hash_buffer(b"a list nothing stored"));

    let operation = working_operation(&repository).await;
    let established = lore_storage::ContentHashes::default();
    assert!(matches!(
        file_matches_node(
            repository.clone(),
            &node,
            node.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error"),
        NodeComparison::Differs
    ));
    assert!(
        file_modification(
            repository,
            &node,
            1,
            node.size,
            &path,
            true,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error")
        .is_modified()
    );
}

/// Content addressed by its own hash needs nothing from the store to be decided,
/// either way.
#[tokio::test]
async fn an_unfragmented_file_is_decided_by_its_own_hash() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(20 * 1024);
    let path = write_working_file(&repository, "unfragmented.bin", &content).await;
    let node = content_node(&content);

    let operation = working_operation(&repository).await;
    let established = lore_storage::ContentHashes::default();
    assert!(matches!(
        file_matches_node(
            repository.clone(),
            &node,
            node.size,
            0,
            &path,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error"),
        NodeComparison::Matches
    ));

    let mut edited = content.clone();
    edited[content.len() / 2] ^= 0xff;
    lore_io::IoDriver::global()
        .write_file_bytes(
            path.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
            bytes::Bytes::from(edited),
            false,
        )
        .await
        .expect("rewrite working file");

    // What the first comparison established answers for the content it read, so the rewrite
    // starts again.
    let established = lore_storage::ContentHashes::default();
    assert!(
        file_modification(
            repository,
            &node,
            1,
            node.size,
            &path,
            true,
            &operation,
            &established,
        )
        .await
        .expect("comparing a readable file must not error")
        .is_modified()
    );
}

/// A file of another size is modified without the file being read at all.
#[tokio::test]
async fn a_file_of_another_size_is_modified_unread() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(20 * 1024);
    let path = write_working_file(&repository, "resized.bin", &content).await;
    let node = content_node(&content[..content.len() - 1]);

    let operation = working_operation(&repository).await;
    assert!(matches!(
        file_modification(
            repository,
            &node,
            1,
            content.len() as u64,
            &path,
            false,
            &operation,
            &lore_storage::ContentHashes::default(),
        )
        .await
        .expect("comparing a readable file must not error"),
        FileModification::ModifiedBySize
    ));
}

/// A file whose modified time is zero, with no time recorded, is read: no record vouches for it.
#[tokio::test]
async fn a_file_at_time_zero_with_no_record_is_read() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let content = pseudo_random_bytes(20 * 1024);
    let path = write_working_file(&repository, "epoch.bin", &content).await;
    let mut committed = content.clone();
    committed[0] ^= 0xff;
    let node = content_node(&committed);

    let operation = working_operation(&repository).await;
    assert!(matches!(
        file_modification(
            repository,
            &node,
            0,
            node.size,
            &path,
            false,
            &operation,
            &lore_storage::ContentHashes::default(),
        )
        .await
        .expect("comparing a readable file must not error"),
        FileModification::ModifiedByHash
    ));
}

fn link_id(byte: u8) -> RepositoryId {
    RepositoryId::from([byte; 16])
}

/// An update made after the registry was read applies to the entry it names and leaves the
/// other entries as they were.
#[tokio::test]
async fn reading_the_link_list_leaves_it_editable() {
    let repository = null_repository().await;
    let state = State::new();

    state
        .link_add(
            repository.clone(),
            link_id(1),
            BranchId::default(),
            Hash::from([1u8; 32]),
            2,
            LinkFlags::NoFlags,
        )
        .await
        .expect("adding the first link");
    state
        .link_add(
            repository.clone(),
            link_id(2),
            BranchId::default(),
            Hash::from([2u8; 32]),
            3,
            LinkFlags::NoFlags,
        )
        .await
        .expect("adding the second link");

    let read = state
        .link_list(repository.clone())
        .await
        .expect("reading the registry");
    assert_eq!(read.len(), 2, "both links must be registered");

    state
        .link_update(
            repository.clone(),
            link_id(1),
            BranchId::default(),
            Hash::from([9u8; 32]),
            2,
        )
        .await
        .expect("updating a link after the registry was read");

    let updated = state
        .link_list(repository)
        .await
        .expect("re-reading the registry");
    assert_eq!(updated.len(), 2, "the update must not drop the other link");
    assert_eq!(
        updated[0].signature,
        Hash::from([9u8; 32]),
        "the update must be visible"
    );
    assert_eq!(
        updated[1].signature,
        Hash::from([2u8; 32]),
        "the untouched link must keep its signature"
    );
}

/// One removal takes every row its selector selects out of the registry, of several repositories,
/// and leaves the others in their order; selecting rows the registry doesn't hold changes nothing.
#[tokio::test]
async fn a_removal_takes_every_row_it_selects_out_of_the_link_list() {
    let repository = null_repository().await;
    let state = State::new();
    for (link, node) in [(1, 2), (2, 3), (1, 4), (3, 5)] {
        state
            .link_add(
                repository.clone(),
                link_id(link),
                BranchId::default(),
                Hash::from([link; 32]),
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("adding a link");
    }

    state
        .link_remove_if_present(repository.clone(), |row| {
            row.registers(link_id(1), 2) || row.registers(link_id(3), 5)
        })
        .await
        .expect("removing the rows");
    state
        .link_remove_if_present(repository.clone(), |row| row.registers(link_id(2), 4))
        .await
        .expect("removing a row the registry doesn't hold");

    let rows: Vec<(RepositoryId, NodeID)> = state
        .link_list(repository)
        .await
        .expect("reading the registry")
        .iter()
        .map(|row| (row.repository(), row.local_node()))
        .collect();
    assert_eq!(rows, vec![(link_id(2), 3), (link_id(1), 4)]);
}

/// A registration of several rows in one edit replaces the row of a repository and node the
/// registry holds, appends the others in order, and leaves the other rows as they were.
#[tokio::test]
async fn a_registration_replaces_the_rows_it_holds_and_appends_the_others() {
    with_state(|repository, state| async move {
        for (link, node) in [(1, 2), (2, 3)] {
            state
                .link_add(
                    repository.clone(),
                    link_id(link),
                    BranchId::default(),
                    Hash::from([link; 32]),
                    node,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("adding a link");
        }
        let branch = BranchId::from([7u8; 16]);
        let flags = LinkFlags::DisableAutoFollow.bits();

        state
            .link_register(
                repository.clone(),
                &[
                    LinkReference::new(link_id(3), branch, Hash::from([3u8; 32]), 5, flags),
                    LinkReference::new(link_id(1), branch, Hash::from([9u8; 32]), 2, flags),
                    LinkReference::new(link_id(3), branch, Hash::from([3u8; 32]), 6, flags),
                ],
            )
            .await
            .expect("registering the rows");

        let rows: Vec<(RepositoryId, NodeID, Hash, BranchId, u32)> = state
            .link_list(repository)
            .await
            .expect("reading the registry")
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
            .collect();
        assert_eq!(
            rows,
            vec![
                (link_id(1), 2, Hash::from([9u8; 32]), branch, flags),
                (link_id(2), 3, Hash::from([2u8; 32]), BranchId::default(), 0),
                (link_id(3), 5, Hash::from([3u8; 32]), branch, flags),
                (link_id(3), 6, Hash::from([3u8; 32]), branch, flags),
            ]
        );
    })
    .await;
}

/// A registration notes every repository it registers a row of, so a save of a changed tree refuses
/// the rows of one it leaves disagreeing on their flags.
#[tokio::test]
async fn a_registration_leaving_a_repositorys_rows_disagreeing_is_refused_on_save() {
    with_state(|repository, state| async move {
        let mounted = add(&state, &repository, ROOT_NODE, file("mounted"), "mounted").await;
        state
            .link_add(
                repository.clone(),
                link_id(1),
                BranchId::default(),
                Hash::from([1u8; 32]),
                mounted,
                LinkFlags::NoFlags,
            )
            .await
            .expect("adding a link");
        let state = reload(&state, &repository).await;
        let added = add(&state, &repository, ROOT_NODE, file("added"), "added").await;
        state
            .link_register(
                repository.clone(),
                &[LinkReference::new(
                    link_id(1),
                    BranchId::default(),
                    Hash::from([1u8; 32]),
                    added,
                    LinkFlags::DisableAutoFollow.bits(),
                )],
            )
            .await
            .expect("registering the row");

        let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
        let refused = state
            .serialize(repository, &token)
            .await
            .expect_err("the rows disagree");
        assert!(refused.is_link_pins_diverge(), "{refused}");
    })
    .await;
}

/// A registration on a registry at its row limit registers a row replacing one the registry
/// holds, the registry keeping its count.
#[tokio::test]
async fn a_registration_on_a_full_registry_replaces_a_row_it_holds() {
    with_state(|repository, state| async move {
        let limit = lore_revision::state::MAX_LINK_COUNT;
        let rows: Vec<LinkReference> = (0..limit as u32)
            .map(|node| {
                LinkReference::new(link_id(1), BranchId::default(), Hash::default(), node, 0)
            })
            .collect();
        state
            .link_register(repository.clone(), &rows)
            .await
            .expect("filling the registry");
        let replacing = LinkReference::new(
            link_id(1),
            BranchId::default(),
            Hash::default(),
            0,
            LinkFlags::DisableAutoFollow.bits(),
        );

        state
            .link_register(repository.clone(), &[replacing])
            .await
            .expect("replacing a row of a full registry");

        let registry = state
            .link_list(repository)
            .await
            .expect("reading the registry");
        assert_eq!(registry.len(), limit);
        assert_eq!(
            (registry[0].local_node(), registry[0].flags()),
            (0, LinkFlags::DisableAutoFollow.bits())
        );
    })
    .await;
}

/// A registration that would take the registry past its row limit is refused as oversized, and
/// registers none of its rows: neither those it appends nor the one it would replace.
#[tokio::test]
async fn a_registration_past_the_row_limit_registers_nothing() {
    with_state(|repository, state| async move {
        let held = (link_id(2), u32::MAX - 1);
        state
            .link_add(
                repository.clone(),
                held.0,
                BranchId::default(),
                Hash::default(),
                held.1,
                LinkFlags::NoFlags,
            )
            .await
            .expect("adding a link");
        let replacing = LinkReference::new(
            held.0,
            BranchId::default(),
            Hash::default(),
            held.1,
            LinkFlags::DisableAutoFollow.bits(),
        );
        let rows: Vec<LinkReference> = std::iter::once(replacing)
            .chain(
                (0..lore_revision::state::MAX_LINK_COUNT as u32).map(|node| {
                    LinkReference::new(link_id(1), BranchId::default(), Hash::default(), node, 0)
                }),
            )
            .collect();

        let refused = state
            .link_register(repository.clone(), &rows)
            .await
            .expect_err("past the limit");

        assert!(refused.is_oversized(), "{refused}");
        let registry: Vec<(RepositoryId, NodeID, u32)> = state
            .link_list(repository)
            .await
            .expect("reading the registry")
            .iter()
            .map(|row| (row.repository(), row.local_node(), row.flags()))
            .collect();
        assert_eq!(registry, vec![(held.0, held.1, LinkFlags::NoFlags.bits())]);
    })
    .await;
}

/// A registration into a link list its caller read registers the rows into that list where the
/// State's serialized link list can't be read, which fails a registration that reads it.
#[tokio::test]
async fn a_registration_into_a_read_link_list_reads_no_list() {
    with_state(|repository, state| async move {
        let other =
            LinkReference::new(link_id(2), BranchId::default(), Hash::from([3u8; 32]), 3, 0);
        let held = LinkReference::new(link_id(1), BranchId::default(), Hash::from([1u8; 32]), 2, 0);
        let moved =
            LinkReference::new(link_id(1), BranchId::default(), Hash::from([2u8; 32]), 2, 0);
        state.set_link_list_hash(Hash::from([9u8; 32]));
        let refused = state
            .link_register(repository.clone(), &[moved])
            .await
            .expect_err("the serialized list can't be read");
        assert!(refused.is_address_not_found(), "{refused}");

        state
            .link_register_into(vec![other, held], &[moved])
            .expect("registering into the list read");

        let rows: Vec<(RepositoryId, NodeID, Hash)> = state
            .link_list(repository)
            .await
            .expect("reading the registry")
            .iter()
            .map(|row| (row.repository(), row.local_node(), row.signature()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (link_id(2), 3, Hash::from([3u8; 32])),
                (link_id(1), 2, Hash::from([2u8; 32]))
            ]
        );
    })
    .await;
}

/// A registration into a link list its caller read keeps the runtime copy where one is loaded,
/// the list passed in left out.
#[tokio::test]
async fn a_registration_into_a_read_link_list_keeps_the_runtime_copy() {
    with_state(|repository, state| async move {
        state
            .link_add(
                repository.clone(),
                link_id(1),
                BranchId::default(),
                Hash::from([1u8; 32]),
                2,
                LinkFlags::NoFlags,
            )
            .await
            .expect("adding a link");
        let stale = LinkReference::new(link_id(3), BranchId::default(), Hash::default(), 4, 0);
        let moved =
            LinkReference::new(link_id(1), BranchId::default(), Hash::from([2u8; 32]), 2, 0);

        state
            .link_register_into(vec![stale], &[moved])
            .expect("registering into the runtime copy");

        let rows: Vec<(RepositoryId, NodeID, Hash)> = state
            .link_list(repository)
            .await
            .expect("reading the registry")
            .iter()
            .map(|row| (row.repository(), row.local_node(), row.signature()))
            .collect();
        assert_eq!(rows, vec![(link_id(1), 2, Hash::from([2u8; 32]))]);
    })
    .await;
}

/// Replacing the row of a link the registry doesn't hold fails as not found, and leaves the
/// registry as it was.
#[tokio::test]
async fn replacing_an_unregistered_link_row_is_not_found() {
    let repository = null_repository().await;
    let state = State::new();
    state
        .link_add(
            repository.clone(),
            link_id(1),
            BranchId::default(),
            Hash::from([1u8; 32]),
            2,
            LinkFlags::NoFlags,
        )
        .await
        .expect("adding the link");

    let unregistered = LinkReference {
        repository: link_id(1),
        local_node: 3,
        flags: LinkFlags::DisableAutoFollow.bits(),
        ..Default::default()
    };
    assert!(
        state
            .link_replace(repository.clone(), unregistered)
            .await
            .expect_err("a link the registry doesn't hold")
            .is_link_not_found()
    );
    let links = state
        .link_list(repository)
        .await
        .expect("reading the registry");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].flags, LinkFlags::NoFlags.bits());
}

/// A node carrying `flags`, named for the name table by its hash.
fn dirty_node(name: &str, flags: NodeFlags) -> Node {
    Node {
        name_hash: lore_storage::hash::hash_string(name),
        flags: flags.bits(),
        ..Default::default()
    }
}

/// Adds `name` under `parent` with `flags` and returns it.
async fn add_dirty_node(
    state: &State,
    repository: Arc<RepositoryContext>,
    parent: NodeID,
    name: &str,
    flags: NodeFlags,
) -> NodeID {
    state
        .node_add(repository, parent, dirty_node(name, flags), name)
        .await
        .expect("adding a node to the walked tree")
}

/// Adds `parent`'s child as [`add_dirty_node`] does, then names it empty in place, past the store
/// rules, as a name table written before they refused an empty name holds it.
async fn add_unnamed_dirty_node(
    state: &State,
    repository: Arc<RepositoryContext>,
    parent: NodeID,
    flags: NodeFlags,
) -> NodeID {
    let added = add_dirty_node(state, repository.clone(), parent, "unnamed", flags).await;
    state
        .plant_node_name_for_tests(repository, added, b"")
        .await;
    added
}

/// The dirty paths of the whole tree, sorted, so the assertions do not depend
/// on the order the sibling chain happens to hold.
async fn walk_dirty_paths(
    state: Arc<State>,
    repository: Arc<RepositoryContext>,
    options: DirtyWalkOptions,
) -> Vec<String> {
    let mut collected = walk_dirty_paths_in_order(state, repository, options).await;
    collected.sort();
    collected
}

/// A dirty directory whose stored name is empty, holding a dirty file, is skipped with what it
/// holds, as the read path refuses the name, and the sibling walked after it is named under their
/// parent.
#[tokio::test]
async fn a_dirty_walk_skips_a_directory_with_an_empty_name() {
    let repository = null_repository().await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    let outer = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "outer",
        NodeFlags::Dirty,
    )
    .await;
    // Added first so the prepending chain walks it last, after the empty name.
    add_dirty_node(&state, repository.clone(), outer, "after.txt", file).await;
    let unnamed = add_unnamed_dirty_node(&state, repository.clone(), outer, NodeFlags::Dirty).await;
    add_dirty_node(&state, repository.clone(), unnamed, "inner.txt", file).await;

    assert_eq!(
        walk_dirty_paths_in_order(state, repository, DirtyWalkOptions::default()).await,
        vec!["outer/after.txt"],
        "nothing below the empty name is recorded, and the sibling keeps its parent's prefix"
    );
}

/// `U+0130` folds to two scalars, so the directory is one byte longer in the
/// buffer's lowercase form than in its written one. The walk pops the whole
/// component off both, or the sibling that follows inherits what is left.
#[tokio::test]
async fn a_component_whose_fold_is_longer_is_popped_off_both_forms() {
    let repository = null_repository().await;
    let state = State::new();

    let folded = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "MESH_\u{130}",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        folded,
        "inner.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "after.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["MESH_\u{130}/inner.txt", "after.txt"],
        "the sibling is named against the root, not against what the fold left"
    );
}

/// A sibling chain longer than one node block, so the walk crosses a block
/// boundary part way along it.
///
/// [`BlockCursor`] holds the block it last read and only fetches another when
/// the node it is asked for is not in that one. A cursor that never moved
/// would read the wrong nodes from the block it opened on, so every chain a
/// test walks has to be long enough to leave it.
#[tokio::test]
async fn a_sibling_chain_spanning_node_blocks_is_walked_whole() {
    const CHILDREN: usize = lore_revision::node::BLOCK_NODE_COUNT + 200;

    let repository = null_repository().await;
    let state = State::new();
    let directory = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "spanning",
        NodeFlags::Dirty,
    )
    .await;
    for index in 0..CHILDREN {
        add_dirty_node(
            &state,
            repository.clone(),
            directory,
            &format!("file_{index:04}.txt"),
            NodeFlags::DirtyModify | NodeFlags::File,
        )
        .await;
    }

    let walked = walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await;
    let expected: Vec<String> = (0..CHILDREN)
        .map(|index| format!("spanning/file_{index:04}.txt"))
        .collect();
    assert_eq!(
        walked, expected,
        "every child is recorded once, whichever block it lives in"
    );
}

/// Points `node`'s sibling link at `sibling`, forging a chain no tree edit
/// produces.
async fn forge_sibling(
    state: &State,
    repository: Arc<RepositoryContext>,
    node: NodeID,
    sibling: NodeID,
) {
    let block = state
        .block(repository, NodeBlock::index(node))
        .await
        .expect("the block holding the node");
    block.write_for_tests().node(Node::index(node)).sibling = sibling;
}

/// The dirty paths under `parent_node`, in the order the walk records them.
async fn walk_dirty_paths_under(
    state: Arc<State>,
    repository: Arc<RepositoryContext>,
    parent_node: NodeID,
    options: DirtyWalkOptions,
) -> Result<Vec<String>, StateError> {
    let mut paths = Vec::new();
    collect_dirty_paths_inner(
        state,
        repository,
        parent_node,
        &mut RelativePathBuf::new(),
        &mut paths,
        options,
    )
    .await?;
    Ok(paths.iter().map(|p| p.as_str().to_string()).collect())
}

/// The dirty paths of the whole tree, in the order the walk records them.
async fn walk_dirty_paths_in_order(
    state: Arc<State>,
    repository: Arc<RepositoryContext>,
    options: DirtyWalkOptions,
) -> Vec<String> {
    walk_dirty_paths_under(state, repository, ROOT_NODE, options)
        .await
        .expect("walking the tree")
}

/// Adding a node prepends it, so each level's chain is the reverse of the
/// order its children were added in here.
#[tokio::test]
async fn dirty_paths_are_recorded_depth_first_along_each_sibling_chain() {
    let repository = null_repository().await;
    let state = State::new();

    let gamma = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "gamma",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "beta.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    let alpha = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "alpha",
        NodeFlags::DirtyModify,
    )
    .await;

    let deep = add_dirty_node(&state, repository.clone(), alpha, "deep", NodeFlags::Dirty).await;
    add_dirty_node(
        &state,
        repository.clone(),
        alpha,
        "one.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        deep,
        "two.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    add_dirty_node(
        &state,
        repository.clone(),
        gamma,
        "four.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        gamma,
        "three.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths_in_order(state, repository, DirtyWalkOptions::default()).await,
        vec![
            "alpha",
            "alpha/one.txt",
            "alpha/deep/two.txt",
            "beta.txt",
            "gamma/three.txt",
            "gamma/four.txt",
        ],
        "each subtree is recorded where its directory sits in its parent's chain"
    );
}

/// A new directory holding nodes is carried by them and records no path of its
/// own, since re-applied it would mark everything the working tree holds below
/// it, marked or not. An empty new directory has nothing to carry it, so it is
/// recorded.
#[tokio::test]
async fn a_new_directory_is_recorded_only_where_it_is_empty() {
    let repository = null_repository().await;
    let state = State::new();

    let added = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "added",
        NodeFlags::DirtyAdd,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        added,
        "leaf.txt",
        NodeFlags::DirtyAdd | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "empty",
        NodeFlags::DirtyAdd,
    )
    .await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["added/leaf.txt", "empty"],
        "the new directory is carried by its file, and the empty one by itself"
    );
}

/// A directory that carries an action of its own and is also descended is
/// recorded before anything below it, so its action is re-applied before the
/// paths under it.
#[tokio::test]
async fn a_directory_is_recorded_before_the_paths_under_it() {
    let repository = null_repository().await;
    let state = State::new();

    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "later.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    let added = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "added",
        NodeFlags::DirtyModify,
    )
    .await;
    let inner = add_dirty_node(
        &state,
        repository.clone(),
        added,
        "inner",
        NodeFlags::DirtyModify,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        inner,
        "leaf.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths_in_order(state, repository, DirtyWalkOptions::default()).await,
        vec!["added", "added/inner", "added/inner/leaf.txt", "later.txt"],
        "a directory precedes its descendants, and its whole subtree precedes its sibling"
    );
}

/// A child the walk passes over — clean, staged where staged paths are
/// skipped, or a directory with nothing dirty under it — leaves its level
/// walking: the siblings behind it are still visited, in chain order.
#[tokio::test]
async fn a_passed_over_child_does_not_end_its_sibling_chain() {
    let repository = null_repository().await;
    let state = State::new();

    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "last.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "empty",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "staged.txt",
        NodeFlags::DirtyModify | NodeFlags::StagedModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "clean.txt",
        NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "first.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths_under(
            state,
            repository,
            ROOT_NODE,
            DirtyWalkOptions {
                skip_staged: true,
                force: false
            }
        )
        .await
        .expect("walking the tree"),
        vec!["first.txt", "last.txt"],
        "the chain is walked past a clean child, a staged child and an empty directory"
    );
}

/// Descent costs a stack entry, not a frame, so nesting past the depth the
/// stack is sized for is walked whole and in constant stack.
#[tokio::test]
async fn a_path_nested_deeper_than_the_walk_stack_is_recorded_in_full() {
    const DEPTH: usize = 1024;

    let repository = null_repository().await;
    let state = State::new();

    let mut parent = ROOT_NODE;
    for level in 0..DEPTH {
        parent = add_dirty_node(
            &state,
            repository.clone(),
            parent,
            &format!("d{level}"),
            NodeFlags::Dirty,
        )
        .await;
    }
    add_dirty_node(
        &state,
        repository.clone(),
        parent,
        "leaf.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    let expected = (0..DEPTH)
        .map(|level| format!("d{level}"))
        .chain(std::iter::once("leaf.txt".to_string()))
        .collect::<Vec<String>>()
        .join("/");
    assert_eq!(
        walk_dirty_paths_in_order(state, repository, DirtyWalkOptions::default()).await,
        vec![expected],
        "the only dirty node is the leaf, named under all {DEPTH} levels above it"
    );
}

/// Every level guards its own sibling chain, so a cycle is reported against
/// the directory whose chain holds it and not against the walk's root.
#[tokio::test]
async fn a_sibling_cycle_below_the_root_is_reported_against_its_own_parent() {
    let repository = null_repository().await;
    let state = State::new();

    let sub = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "sub",
        NodeFlags::Dirty,
    )
    .await;
    let second = add_dirty_node(
        &state,
        repository.clone(),
        sub,
        "second.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    let first = add_dirty_node(
        &state,
        repository.clone(),
        sub,
        "first.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    forge_sibling(&state, repository.clone(), second, first).await;

    let error = walk_dirty_paths_under(
        state,
        repository,
        ROOT_NODE,
        DirtyWalkOptions {
            skip_staged: false,
            force: false,
        },
    )
    .await
    .expect_err("a sibling chain that loops must be reported");
    let hierarchy = error
        .as_invalid_node_hierarchy()
        .unwrap_or_else(|| panic!("a looping chain is an invalid hierarchy, got {error}"));
    assert_eq!(
        hierarchy.expected_parent, sub,
        "the guard that tripped belongs to the level holding the cycle"
    );
}

/// Only a directory holds a chain to walk. A link's children live in another
/// repository's state and a file has none, so a walk rooted at either records
/// nothing, and from above they are recorded without being descended.
#[tokio::test]
async fn a_link_or_file_walk_root_is_not_descended() {
    let repository = null_repository().await;
    let state = State::new();

    let link = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "link",
        NodeFlags::DirtyModify | NodeFlags::Link,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        link,
        "linked.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    let file = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "file.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        file,
        "under.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert!(
        walk_dirty_paths_under(
            state.clone(),
            repository.clone(),
            link,
            DirtyWalkOptions {
                skip_staged: false,
                force: false
            }
        )
        .await
        .expect("walking a link")
        .is_empty(),
        "a link is not descended"
    );
    assert!(
        walk_dirty_paths_under(
            state.clone(),
            repository.clone(),
            file,
            DirtyWalkOptions {
                skip_staged: false,
                force: false
            }
        )
        .await
        .expect("walking a file")
        .is_empty(),
        "a file is not descended"
    );
    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["file.txt", "link"],
        "both are recorded from above, neither is descended"
    );
}

/// A `DirtyDelete` or `DirtyMove` directory is re-applied whole, so the walk
/// records it and stops. Descending would collect descendants the parent
/// action already covers.
///
/// A directory that is merely propagated-dirty is the opposite case and is in
/// the same tree: it carries no action of its own, contributes no path, and
/// must still be descended to reach the file that made it dirty.
#[tokio::test]
async fn a_deleted_or_moved_directory_is_recorded_without_descending() {
    let repository = null_repository().await;
    let state = State::new();

    let removed = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "removed",
        NodeFlags::DirtyDelete,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        removed,
        "inside.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    let moved = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "moved",
        NodeFlags::DirtyMove,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        moved,
        "carried.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    let touched = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "touched",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        touched,
        "edited.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["moved", "removed", "touched/edited.txt"],
        "a deleted or moved directory is recorded and not descended, \
             and a propagated-dirty directory is descended and not recorded"
    );
}

/// The paths `State::collect_dirty_paths` collects at `root`, whose path is `path`: those staged
/// with what the working tree holds below them, then the directories staged as themselves, each
/// sorted.
async fn stage_targets(
    state: &State,
    repository: Arc<RepositoryContext>,
    root: NodeID,
    path: &str,
) -> (Vec<String>, Vec<String>) {
    let path = RelativePath::new_from_initial_path(path).expect("a clean relative path");
    let collected = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            state.collect_dirty_paths(repository, root, path),
        )
        .await
        .expect("collecting the stage's targets");
    let spelled = |paths: &[RelativePath]| {
        let mut spelled: Vec<String> = paths.iter().map(|path| path.as_str().to_string()).collect();
        spelled.sort();
        spelled
    };
    (spelled(&collected.paths), spelled(&collected.directories))
}

/// Each directory marked moved is a target of its own, whatever it holds: empty directories two
/// levels deep, a deletion, an unchanged node, a node the view leaves out; and so is an empty one
/// named itself. The marked changes below them are targets of their own too.
#[tokio::test]
async fn each_moved_directory_is_a_stage_target_of_its_own() {
    let repository = null_repository_viewing(&["secret.bin"]).await;
    let state = State::new();
    let add = async |parent, name, flags| {
        add_dirty_node(&state, repository.clone(), parent, name, flags).await
    };

    let moved = add(ROOT_NODE, "dir", NodeFlags::DirtyMove).await;
    let sub = add(moved, "Sub", NodeFlags::DirtyMove).await;
    add(sub, "Deep", NodeFlags::DirtyMove).await;
    let other = add(moved, "Other", NodeFlags::DirtyMove).await;
    let emptied = add(ROOT_NODE, "emptied", NodeFlags::DirtyMove).await;
    add(
        emptied,
        "gone.txt",
        NodeFlags::DirtyDelete | NodeFlags::File,
    )
    .await;
    let kept = add(ROOT_NODE, "kept", NodeFlags::DirtyMove).await;
    add(kept, "a.txt", NodeFlags::File).await;
    let hidden = add(ROOT_NODE, "hidden", NodeFlags::DirtyMove).await;
    add(hidden, "secret.bin", NodeFlags::DirtyMove | NodeFlags::File).await;

    assert_eq!(
        stage_targets(&state, repository.clone(), ROOT_NODE, "").await,
        (
            vec!["emptied/gone.txt".to_string()],
            [
                "dir",
                "dir/Other",
                "dir/Sub",
                "dir/Sub/Deep",
                "emptied",
                "hidden",
                "kept"
            ]
            .map(String::from)
            .to_vec()
        )
    );
    assert_eq!(
        stage_targets(&state, repository, other, "dir/Other").await,
        (Vec::new(), vec!["dir/Other".to_string()])
    );
}

/// Each directory marked added is a target of its own, whatever it holds, beside the marked
/// changes below it; a staged add is a path staged with what the working tree holds below it, as
/// it holds what staging put there.
#[tokio::test]
async fn each_added_directory_is_a_stage_target_of_its_own() {
    let repository = null_repository().await;
    let state = State::new();
    let add = async |parent, name, flags| {
        add_dirty_node(&state, repository.clone(), parent, name, flags).await
    };

    add(ROOT_NODE, "empty", NodeFlags::DirtyAdd).await;
    let holding = add(ROOT_NODE, "holding", NodeFlags::DirtyAdd).await;
    add(holding, "a.txt", NodeFlags::DirtyAdd | NodeFlags::File).await;
    let staged = add(
        ROOT_NODE,
        "staged",
        NodeFlags::DirtyAdd | NodeFlags::StagedAdd,
    )
    .await;
    add(staged, "b.txt", NodeFlags::DirtyAdd | NodeFlags::File).await;

    assert_eq!(
        stage_targets(&state, repository, ROOT_NODE, "").await,
        (
            ["holding/a.txt", "staged", "staged/b.txt"]
                .map(String::from)
                .to_vec(),
            ["empty", "holding"].map(String::from).to_vec()
        )
    );
}

/// A moved directory's moved files, and a moved file and an added empty directory elsewhere, are
/// targets of their own beside the directories.
#[tokio::test]
async fn the_stage_targets_of_a_moved_directory_holding_files_are_it_and_its_files() {
    let repository = null_repository().await;
    let state = State::new();
    let moved_file = NodeFlags::DirtyMove | NodeFlags::File;

    let moved = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "e",
        NodeFlags::DirtyMove,
    )
    .await;
    add_dirty_node(&state, repository.clone(), moved, "a.txt", moved_file).await;
    let sub = add_dirty_node(
        &state,
        repository.clone(),
        moved,
        "sub",
        NodeFlags::DirtyMove,
    )
    .await;
    add_dirty_node(&state, repository.clone(), sub, "b.txt", moved_file).await;
    add_dirty_node(&state, repository.clone(), ROOT_NODE, "g.txt", moved_file).await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "new",
        NodeFlags::DirtyAdd,
    )
    .await;

    assert_eq!(
        stage_targets(&state, repository, ROOT_NODE, "").await,
        (
            ["e/a.txt", "e/sub/b.txt", "g.txt"]
                .map(String::from)
                .to_vec(),
            ["e", "e/sub", "new"].map(String::from).to_vec()
        )
    );
}

/// The buffer the walk names into carries the whole ancestry, and a sibling
/// visited after a descent is named against its own parent again.
///
/// A child is prepended into the sibling chain, so the subdirectory added
/// last at each level is walked first and the file beside it is named once the
/// descent has returned.
#[tokio::test]
async fn a_nested_dirty_file_carries_the_whole_prefix() {
    let repository = null_repository().await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    let mut parent = ROOT_NODE;
    for (directory, name) in [
        ("assets", "a.txt"),
        ("meshes", "b.txt"),
        ("rock", "c.txt"),
        ("detail", "d.txt"),
    ] {
        parent = add_dirty_node(
            &state,
            repository.clone(),
            parent,
            directory,
            NodeFlags::Dirty,
        )
        .await;
        add_dirty_node(&state, repository.clone(), parent, name, file).await;
    }
    add_dirty_node(&state, repository.clone(), parent, "e.txt", file).await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec![
            "assets/a.txt",
            "assets/meshes/b.txt",
            "assets/meshes/rock/c.txt",
            "assets/meshes/rock/detail/d.txt",
            "assets/meshes/rock/detail/e.txt",
        ],
    );
}

/// Three subtrees under one parent, each of a different depth. Every path is
/// named against the parent and not against whatever the subtree walked
/// before it left behind.
#[tokio::test]
async fn sibling_subtrees_at_one_depth_are_named_against_their_parent() {
    let repository = null_repository().await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    for (subtree, depth) in [("left", 1usize), ("middle", 2), ("right", 3)] {
        let mut parent = add_dirty_node(
            &state,
            repository.clone(),
            ROOT_NODE,
            subtree,
            NodeFlags::Dirty,
        )
        .await;
        for level in 0..depth {
            add_dirty_node(&state, repository.clone(), parent, "leaf.txt", file).await;
            parent = add_dirty_node(
                &state,
                repository.clone(),
                parent,
                &format!("level_{level}"),
                NodeFlags::Dirty,
            )
            .await;
        }
        add_dirty_node(&state, repository.clone(), parent, "leaf.txt", file).await;
    }

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec![
            "left/leaf.txt",
            "left/level_0/leaf.txt",
            "middle/leaf.txt",
            "middle/level_0/leaf.txt",
            "middle/level_0/level_1/leaf.txt",
            "right/leaf.txt",
            "right/level_0/leaf.txt",
            "right/level_0/level_1/leaf.txt",
            "right/level_0/level_1/level_2/leaf.txt",
        ],
    );
}

/// A directory carrying an action of its own is recorded and then descended,
/// and the path recorded for it is its own however deep its children go.
#[tokio::test]
async fn a_directory_is_recorded_before_it_is_descended() {
    let repository = null_repository().await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    add_dirty_node(&state, repository.clone(), ROOT_NODE, "tail.txt", file).await;
    let added = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "added",
        NodeFlags::DirtyModify,
    )
    .await;
    add_dirty_node(&state, repository.clone(), added, "leaf.txt", file).await;
    let deeper = add_dirty_node(
        &state,
        repository.clone(),
        added,
        "deeper",
        NodeFlags::DirtyModify,
    )
    .await;
    add_dirty_node(&state, repository.clone(), deeper, "deep.txt", file).await;

    assert_eq!(
        walk_dirty_paths_in_order(state, repository, DirtyWalkOptions::default()).await,
        vec![
            "added",
            "added/deeper",
            "added/deeper/deep.txt",
            "added/leaf.txt",
            "tail.txt",
        ],
        "a directory is recorded before it is descended, and its own path \
             is not extended by what its children append"
    );
}

/// A node the filter excludes is neither recorded nor descended, and the
/// siblings walked after it are still named against their own parent.
///
/// The excluded node sits in the middle of the chain: children are prepended,
/// so `blocked` is walked between `gamma` and `alpha`.
#[tokio::test]
async fn siblings_after_a_filtered_node_keep_their_own_prefix() {
    let repository = null_repository_excluding(&["blocked"]).await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    let alpha = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "alpha",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(&state, repository.clone(), alpha, "one.txt", file).await;
    let blocked = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "blocked",
        NodeFlags::DirtyAdd,
    )
    .await;
    add_dirty_node(&state, repository.clone(), blocked, "hidden.txt", file).await;
    let gamma = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "gamma",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(&state, repository.clone(), gamma, "two.txt", file).await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["alpha/one.txt", "gamma/two.txt"],
        "the excluded subtree is pruned and the sibling after it is named \
             against the root"
    );
}

/// A dirty file whose stored name is empty is skipped, as the read path refuses the name, and is
/// not recorded as its parent's path; its sibling is recorded.
#[tokio::test]
async fn a_dirty_walk_skips_a_file_with_an_empty_name() {
    let repository = null_repository().await;
    let state = State::new();

    let file = NodeFlags::DirtyModify | NodeFlags::File;
    let outer = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "outer",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(&state, repository.clone(), outer, "x.txt", file).await;
    add_unnamed_dirty_node(&state, repository.clone(), outer, file).await;

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["outer/x.txt"],
    );
}

/// The commit walk records nothing for a node that is also staged: its action
/// belongs to the revision being written. Every other caller wants both.
#[tokio::test]
async fn a_staged_node_is_recorded_only_when_staged_nodes_are_wanted() {
    let repository = null_repository().await;
    let state = State::new();

    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "staged.txt",
        NodeFlags::DirtyModify | NodeFlags::File | NodeFlags::StagedModify,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "dirty_only.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths(
            state.clone(),
            repository.clone(),
            DirtyWalkOptions {
                skip_staged: true,
                force: false,
            },
        )
        .await,
        vec!["dirty_only.txt"],
        "a staged node is already in the commit and must not be re-applied"
    );
    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["dirty_only.txt", "staged.txt"],
        "without skip_staged both carry an action to record"
    );
}

/// A path the view excludes cannot be re-applied against a checkout that
/// never materializes it, so it is not recorded. `force` records it anyway.
#[tokio::test]
async fn a_filtered_path_is_recorded_only_under_force() {
    let repository = null_repository_viewing(&["ignored.txt"]).await;
    let state = State::new();

    for name in ["ignored.txt", "kept.txt"] {
        add_dirty_node(
            &state,
            repository.clone(),
            ROOT_NODE,
            name,
            NodeFlags::DirtyModify | NodeFlags::File,
        )
        .await;
    }

    assert_eq!(
        walk_dirty_paths(
            state.clone(),
            repository.clone(),
            DirtyWalkOptions::default()
        )
        .await,
        vec!["kept.txt"],
        "an excluded path has no checkout to be re-applied against"
    );
    assert_eq!(
        walk_dirty_paths(
            state,
            repository,
            DirtyWalkOptions {
                skip_staged: false,
                force: true,
            },
        )
        .await,
        vec!["ignored.txt", "kept.txt"],
        "force bypasses the filter"
    );
}

/// The ignore file has no say over a node the tree tracks, one the revision it was built on holds,
/// so a dirty mark on one is recorded below a directory the ignore file names. An add or a copy
/// merely marked dirty there is not: the revision holds neither, and the ignore file leaves them
/// out.
#[tokio::test]
async fn a_tracked_path_the_ignore_file_names_is_recorded_and_a_marked_add_or_copy_is_not() {
    let repository = null_repository_excluding(&["build/"]).await;
    let token = repository
        .try_write_token()
        .expect("a null context carries a write token");

    let committed = State::new();
    let build = add_dirty_node(
        &committed,
        repository.clone(),
        ROOT_NODE,
        "build",
        NodeFlags::NoFlags,
    )
    .await;
    let tracked = add_dirty_node(
        &committed,
        repository.clone(),
        build,
        "tracked.o",
        NodeFlags::File,
    )
    .await;
    committed.set_revision_number(1);
    let revision = committed
        .serialize(repository.clone(), token)
        .await
        .expect("serializing the committed revision");

    let state = State::deserialize(repository.clone(), revision)
        .await
        .expect("deserializing the revision to build on");
    state.reparent_onto(revision);
    state
        .node_mark(
            &repository,
            tracked,
            Mark::dirty(
                NodeFlags::DirtyModify,
                Ext::Set(NodeExtFlags::NoFlags),
                true,
            ),
        )
        .await
        .expect("marking the tracked file");
    for (name, action) in [
        ("new.o", NodeFlags::DirtyAdd),
        ("copy.o", NodeFlags::DirtyCopy),
    ] {
        add_dirty_node(
            &state,
            repository.clone(),
            build,
            name,
            action | NodeFlags::File,
        )
        .await;
    }

    assert_eq!(
        walk_dirty_paths(state, repository, DirtyWalkOptions::default()).await,
        vec!["build/tracked.o"],
        "the tracked file is carried, and the add and the copy beside it are not"
    );
}

/// Excluding a directory prunes its subtree: the filter is asked about the
/// directory before the walk descends into it, so a path below an excluded
/// directory is never reached.
#[tokio::test]
async fn an_excluded_directory_is_not_descended() {
    let repository = null_repository_viewing(&["build"]).await;
    let state = State::new();

    let build = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "build",
        NodeFlags::Dirty,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        build,
        "artifact.o",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "kept.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;

    assert_eq!(
        walk_dirty_paths(
            state.clone(),
            repository.clone(),
            DirtyWalkOptions::default()
        )
        .await,
        vec!["kept.txt"],
        "the subtree of an excluded directory is not walked"
    );
    assert_eq!(
        walk_dirty_paths(
            state,
            repository,
            DirtyWalkOptions {
                skip_staged: false,
                force: true,
            },
        )
        .await,
        vec!["build/artifact.o", "kept.txt"],
        "force reaches what the exclusion pruned"
    );
}

/// The walk descends only directories. Nothing below a link is in this state,
/// and `Node::child` means nothing on a file - it holds a modification time.
#[tokio::test]
async fn walking_from_anything_but_a_directory_records_nothing() {
    let repository = null_repository().await;
    let state = State::new();

    let file = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "file.txt",
        NodeFlags::DirtyModify | NodeFlags::File,
    )
    .await;
    let link = add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "link",
        NodeFlags::Dirty | NodeFlags::Link,
    )
    .await;

    for (label, node) in [("a file", file), ("a link", link)] {
        let mut paths = Vec::new();
        collect_dirty_paths_inner(
            state.clone(),
            repository.clone(),
            node,
            &mut RelativePathBuf::new(),
            &mut paths,
            DirtyWalkOptions::default(),
        )
        .await
        .expect("walking from a non-directory");
        assert!(paths.is_empty(), "walking from {label} records nothing");
    }
}

/// Most states are read for their header alone, so the block-loading permits
/// are allocated by the first block load and not by reading the state.
#[tokio::test]
async fn the_block_loading_permits_are_allocated_by_the_first_block_load() {
    let repository = null_repository().await;
    let state = State::new();
    add_dirty_node(
        &state,
        repository.clone(),
        ROOT_NODE,
        "file.txt",
        NodeFlags::File,
    )
    .await;
    let token = repository
        .try_write_token()
        .expect("a null context carries a write token");
    let signature = state
        .serialize(repository.clone(), token)
        .await
        .expect("serializing the state");

    let loaded = State::deserialize(repository.clone(), signature)
        .await
        .expect("deserializing the state");
    assert!(
        loaded.block_loading.get().is_none(),
        "reading the state allocated the permits"
    );

    loaded
        .block(repository.clone(), 0)
        .await
        .expect("loading the first node block");
    assert!(
        loaded.block_loading.get().is_some(),
        "loading a block allocated no permits"
    );
}

/// The changes a diff from `from` to `to` emits, as each one's action and path, in the order
/// it emits them. The diff runs in an execution context, which the events it sends need.
async fn diff_in_order(
    repository: Arc<RepositoryContext>,
    from: Arc<State>,
    to: Arc<State>,
) -> Vec<(FileAction, String)> {
    let walk = async move {
        ChangeStream::spawn(async move |changes| {
            diff(
                repository.clone(),
                from,
                repository,
                to,
                None,
                None,
                &changes,
                FilterMode::Full,
            )
            .await
        })
        .collect()
        .await
    };
    LORE_CONTEXT
        .scope(setup_test_execution(), walk)
        .await
        .expect("diffing the trees")
        .iter()
        .map(|change| {
            let path = change.resolved_side().mapping.path.as_str().to_string();
            (change.action, path)
        })
        .collect()
}

/// Asserts that `emitted` holds what `expected` names, as often, and names every directory
/// before what it holds. A path named twice, as an unnamed directory is under its parent's
/// name, is held to that at its first.
///
/// A hierarchy is walked by several tasks at once, so siblings come in no fixed order.
fn assert_emitted_parents_first(
    emitted: Vec<(FileAction, String)>,
    expected: &[(FileAction, String)],
    message: &str,
) {
    let by_path = |changes: &mut Vec<(FileAction, String)>| {
        changes.sort_by(|lhs, rhs| (&lhs.1, lhs.0 as u16).cmp(&(&rhs.1, rhs.0 as u16)));
    };
    let mut sorted = emitted.clone();
    by_path(&mut sorted);
    let mut wanted = expected.to_vec();
    by_path(&mut wanted);
    assert_eq!(sorted, wanted, "{message}");
    for (index, (_, path)) in emitted.iter().enumerate() {
        if emitted[..index].iter().any(|(_, earlier)| earlier == path) {
            continue;
        }
        let below = format!("{path}/");
        assert!(
            emitted[..index]
                .iter()
                .all(|(_, earlier)| !earlier.starts_with(&below)),
            "{message}: {path} came after something it holds, in {emitted:?}"
        );
    }
}

/// A directory added or deleted as a whole is emitted before what it holds, and a link below
/// it is emitted without what it holds.
#[tokio::test]
async fn a_hierarchy_is_emitted_parents_first() {
    let repository = null_repository().await;
    let empty = State::new();
    let tree = State::new();
    let directory = NodeFlags::NoFlags;

    let top = add_dirty_node(&tree, repository.clone(), ROOT_NODE, "top", directory).await;
    let mount = add_dirty_node(&tree, repository.clone(), top, "mount", NodeFlags::Link).await;
    add_dirty_node(
        &tree,
        repository.clone(),
        mount,
        "held.txt",
        NodeFlags::File,
    )
    .await;
    add_dirty_node(&tree, repository.clone(), top, "empty", directory).await;
    add_dirty_node(
        &tree,
        repository.clone(),
        top,
        "middle.txt",
        NodeFlags::File,
    )
    .await;
    let first = add_dirty_node(&tree, repository.clone(), top, "first", directory).await;
    let inner = add_dirty_node(&tree, repository.clone(), first, "inner", directory).await;
    add_dirty_node(&tree, repository.clone(), inner, "two.txt", NodeFlags::File).await;
    add_dirty_node(&tree, repository.clone(), first, "one.txt", NodeFlags::File).await;

    let order = [
        "top",
        "top/first",
        "top/first/one.txt",
        "top/first/inner",
        "top/first/inner/two.txt",
        "top/middle.txt",
        "top/empty",
        "top/mount",
    ];
    for (action, from, to) in [
        (FileAction::Add, empty.clone(), tree.clone()),
        (FileAction::Delete, tree, empty),
    ] {
        let expected: Vec<_> = order
            .iter()
            .map(|path| (action, path.to_string()))
            .collect();
        assert_emitted_parents_first(
            diff_in_order(repository.clone(), from, to).await,
            &expected,
            &format!(
                "a {action:?} emits each directory before what it holds, and nothing a link holds"
            ),
        );
    }
}

/// Adds the file `name` under `parent`, carrying the file identity `identity`.
async fn add_identified_file(
    state: &State,
    repository: Arc<RepositoryContext>,
    parent: NodeID,
    name: &str,
    identity: u8,
) -> NodeID {
    let mut node = dirty_node(name, NodeFlags::File);
    node.address = Address {
        hash: Hash::hash_buffer(name.as_bytes()),
        context: [identity; 16].into(),
    };
    state
        .node_add(repository, parent, node, name)
        .await
        .expect("adding a file to the walked tree")
}

/// A change as its action, its path and the path a move came from.
fn change_key(change: &lore_revision::change::NodeChange) -> (u16, String, String) {
    (
        change.action as u16,
        change.path().as_str().to_string(),
        change
            .move_source()
            .map_or_else(String::new, |source| source.as_str().to_string()),
    )
}

/// A sync lists a directory deleted as a whole once, and what the listed changes and its
/// expansion name together is what the full diff names. A file moved out of a deleted directory
/// into an added one is listed as the move, and the expansion doesn't repeat it.
#[tokio::test]
async fn a_whole_directory_is_listed_once_and_expands_to_the_full_diff() {
    let repository = null_repository().await;
    let from = State::new();
    let to = State::new();
    let directory = NodeFlags::NoFlags;

    for state in [&from, &to] {
        let kept = add_dirty_node(state, repository.clone(), ROOT_NODE, "kept", directory).await;
        add_identified_file(state, repository.clone(), kept, "same.txt", 9).await;
    }
    let gone = add_dirty_node(&from, repository.clone(), ROOT_NODE, "gone", directory).await;
    add_identified_file(&from, repository.clone(), gone, "a.txt", 1).await;
    let sub = add_dirty_node(&from, repository.clone(), gone, "sub", directory).await;
    add_identified_file(&from, repository.clone(), sub, "b.txt", 2).await;
    add_identified_file(&from, repository.clone(), gone, "moved.txt", 3).await;

    let new = add_dirty_node(&to, repository.clone(), ROOT_NODE, "new", directory).await;
    add_identified_file(&to, repository.clone(), new, "c.txt", 4).await;
    let deep = add_dirty_node(&to, repository.clone(), new, "deep", directory).await;
    add_identified_file(&to, repository.clone(), deep, "d.txt", 5).await;
    add_identified_file(&to, repository.clone(), new, "arrived.txt", 3).await;

    let walk = async move {
        let full = diff_collect(
            repository.clone(),
            from.clone(),
            repository.clone(),
            to.clone(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("the full diff");
        let (listed, subtrees) = diff_collect_subtrees(
            repository.clone(),
            from,
            repository.clone(),
            to,
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        let mut expanded = Vec::new();
        for change in listed.iter().filter(|change| change.flags.is_subtree()) {
            let mut expansion = subtrees.expand(change);
            while let Some(below) = expansion.next().await {
                expanded.push(below);
            }
            expansion.finish().await.expect("expanding a subtree");
        }
        (full, listed, expanded)
    };
    let (full, listed, expanded) = LORE_CONTEXT.scope(setup_test_execution(), walk).await;

    let mut subtrees: Vec<_> = listed
        .iter()
        .filter(|change| change.flags.is_subtree())
        .map(change_key)
        .collect();
    subtrees.sort();
    assert_eq!(
        subtrees,
        vec![(FileAction::Delete as u16, "gone".to_string(), String::new())],
        "a directory deleted as a whole is one subtree change, and one added isn't"
    );
    assert!(
        listed.iter().any(|change| change_key(change)
            == (
                FileAction::Move as u16,
                "new/arrived.txt".to_string(),
                "gone/moved.txt".to_string()
            )),
        "the move between the two subtrees is listed: {listed:?}"
    );
    assert_eq!(
        listed.len(),
        6,
        "the added directory is listed file by file, and nothing else is: {listed:?}"
    );

    let mut together: Vec<_> = listed.iter().chain(&expanded).map(change_key).collect();
    together.sort();
    let mut wanted: Vec<_> = full.iter().map(change_key).collect();
    wanted.sort();
    assert_eq!(
        together, wanted,
        "the listed changes and their expansions are the full diff"
    );
}

/// Two files below a deleted directory sharing a file identity with an add are both listed, one
/// as the move and the other as a delete of its own, and the expansion repeats neither.
#[tokio::test]
async fn files_of_a_deleted_directory_sharing_an_identity_with_an_add_are_listed_once() {
    let repository = null_repository().await;
    let from = State::new();
    let to = State::new();
    let directory = NodeFlags::NoFlags;

    let twin = async |state: &State, parent: NodeID, name: &str| {
        let mut node = crate::repository::test_helpers::file_node(b"twin");
        node.name_hash = lore_storage::hash::hash_string(name);
        node.address.context = [7; 16].into();
        state
            .node_add(repository.clone(), parent, node, name)
            .await
            .expect("adding a twin");
    };
    let new = add_dirty_node(&to, repository.clone(), ROOT_NODE, "new", directory).await;
    twin(&to, new, "arrived.txt").await;
    let gone = add_dirty_node(&from, repository.clone(), ROOT_NODE, "gone", directory).await;
    twin(&from, gone, "one.txt").await;
    twin(&from, gone, "two.txt").await;
    add_identified_file(&from, repository.clone(), gone, "other.txt", 8).await;

    let walk = async move {
        let full = diff_collect(
            repository.clone(),
            from.clone(),
            repository.clone(),
            to.clone(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("the full diff");
        let (listed, subtrees) = diff_collect_subtrees(
            repository.clone(),
            from,
            repository.clone(),
            to,
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        let mut expanded = Vec::new();
        for change in listed.iter().filter(|change| change.flags.is_subtree()) {
            let mut expansion = subtrees.expand(change);
            while let Some(below) = expansion.next().await {
                expanded.push(below);
            }
            expansion.finish().await.expect("expanding a subtree");
        }
        (full, listed, expanded)
    };
    let (full, listed, expanded) = LORE_CONTEXT.scope(setup_test_execution(), walk).await;

    let expanded_paths: Vec<_> = expanded
        .iter()
        .map(|change| change.path().as_str().to_string())
        .collect();
    assert_eq!(
        expanded_paths,
        vec!["gone/other.txt".to_string()],
        "the expansion holds only the file no add shares an identity with"
    );
    let mut together: Vec<_> = listed.iter().chain(&expanded).map(change_key).collect();
    together.sort();
    let mut wanted: Vec<_> = full.iter().map(change_key).collect();
    wanted.sort();
    assert_eq!(
        together, wanted,
        "the listed changes and the expansion are the full diff"
    );
}

/// A directory moved to another parent is a deleted directory whose every file is listed as the
/// move to its new place, and the expansion holds only the directories the moves leave behind.
#[tokio::test]
async fn a_directory_moved_to_another_parent_lists_each_file_as_a_move_once() {
    let repository = null_repository().await;
    let from = State::new();
    let to = State::new();
    let directory = NodeFlags::NoFlags;

    let gone = add_dirty_node(&from, repository.clone(), ROOT_NODE, "gone", directory).await;
    let gone_inner = add_dirty_node(&from, repository.clone(), gone, "inner", directory).await;
    let new = add_dirty_node(&to, repository.clone(), ROOT_NODE, "new", directory).await;
    let moved = add_dirty_node(&to, repository.clone(), new, "moved", directory).await;
    let moved_inner = add_dirty_node(&to, repository.clone(), moved, "inner", directory).await;
    let mut files = 0;
    for identity in 10..50u8 {
        let name = format!("{identity}.txt");
        add_identified_file(&from, repository.clone(), gone, &name, identity).await;
        add_identified_file(&to, repository.clone(), moved, &name, identity).await;
        files += 1;
    }
    for identity in 100..110u8 {
        let name = format!("{identity}.txt");
        add_identified_file(&from, repository.clone(), gone_inner, &name, identity).await;
        add_identified_file(&to, repository.clone(), moved_inner, &name, identity).await;
        files += 1;
    }

    let walk = async move {
        let full = diff_collect(
            repository.clone(),
            from.clone(),
            repository.clone(),
            to.clone(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("the full diff");
        let (listed, subtrees) = diff_collect_subtrees(
            repository.clone(),
            from,
            repository.clone(),
            to,
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        let mut expanded = Vec::new();
        for change in listed.iter().filter(|change| change.flags.is_subtree()) {
            let mut expansion = subtrees.expand(change);
            while let Some(below) = expansion.next().await {
                expanded.push(below);
            }
            expansion.finish().await.expect("expanding a subtree");
        }
        (full, listed, expanded)
    };
    let (full, listed, expanded) = LORE_CONTEXT.scope(setup_test_execution(), walk).await;

    let subtree_paths: Vec<_> = listed
        .iter()
        .filter(|change| change.flags.is_subtree())
        .map(|change| change.path().as_str().to_string())
        .collect();
    assert_eq!(subtree_paths, vec!["gone".to_string()]);
    let moves: Vec<_> = listed
        .iter()
        .filter(|change| change.action == FileAction::Move)
        .map(change_key)
        .collect();
    assert_eq!(moves.len(), files, "each file is one move: {listed:?}");
    assert!(
        moves.iter().all(|(_, path, source)| {
            source.starts_with("gone/")
                && path.strip_prefix("new/moved/") == source.strip_prefix("gone/")
        }),
        "each move carries a file to the same place in the moved directory: {moves:?}"
    );
    let mut expanded_paths: Vec<_> = expanded
        .iter()
        .map(|change| change.path().as_str().to_string())
        .collect();
    expanded_paths.sort();
    assert_eq!(
        expanded_paths,
        vec!["gone/inner".to_string()],
        "the expansion repeats no file the moves list"
    );
    let mut together: Vec<_> = listed.iter().chain(&expanded).map(change_key).collect();
    together.sort();
    let mut wanted: Vec<_> = full.iter().map(change_key).collect();
    wanted.sort();
    assert_eq!(
        together, wanted,
        "the listed changes and the expansion are the full diff"
    );
}

/// Expanding a level of a deleted directory yields the nodes directly below it, a directory among
/// them as a subtree change of its own, and nothing below that.
#[tokio::test]
async fn a_level_of_a_deleted_directory_holds_its_children_alone() {
    let repository = null_repository().await;
    let from = State::new();
    let to = State::new();
    let directory = NodeFlags::NoFlags;

    let gone = add_dirty_node(&from, repository.clone(), ROOT_NODE, "gone", directory).await;
    add_identified_file(&from, repository.clone(), gone, "a.txt", 1).await;
    let sub = add_dirty_node(&from, repository.clone(), gone, "sub", directory).await;
    add_identified_file(&from, repository.clone(), sub, "b.txt", 2).await;

    let walk = async move {
        let (listed, subtrees) = diff_collect_subtrees(
            repository.clone(),
            from,
            repository.clone(),
            to,
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        let gone = listed
            .iter()
            .find(|change| change.flags.is_subtree())
            .expect("the deleted directory is a subtree change");
        let mut level = subtrees.expand_level(gone);
        let mut below = Vec::new();
        while let Some(change) = level.next().await {
            below.push((
                change.path().as_str().to_string(),
                change.flags.is_subtree(),
            ));
        }
        level.finish().await.expect("expanding a level");
        below
    };
    let mut below = LORE_CONTEXT.scope(setup_test_execution(), walk).await;
    below.sort();
    assert_eq!(
        below,
        vec![
            ("gone/a.txt".to_string(), false),
            ("gone/sub".to_string(), true),
        ]
    );
}

/// A child whose stored name the read path refuses, written before a rule refused it, is left
/// out of a directory added or deleted as a whole, as a listing leaves it out, and its siblings
/// are emitted.
#[tokio::test]
async fn a_hierarchy_leaves_out_a_child_whose_name_the_read_path_refuses() {
    let repository = null_repository().await;
    let empty = State::new();
    let tree = State::new();

    let top = add_dirty_node(
        &tree,
        repository.clone(),
        ROOT_NODE,
        "top",
        NodeFlags::NoFlags,
    )
    .await;
    add_dirty_node(&tree, repository.clone(), top, "kept.txt", NodeFlags::File).await;
    let planted = add_dirty_node(&tree, repository.clone(), top, "planted", NodeFlags::File).await;
    let block_index = NodeBlock::index(planted);
    let block = tree
        .block_with_nametable(repository.clone(), block_index)
        .await
        .expect("the block reads back");
    {
        let mut writer = block.write_for_tests();
        let node = *writer.node(Node::index(planted));
        let (offset, length) = writer
            .node_name_store_unchecked(b".URC", node.name_offset, node.name_length)
            .expect("the unchecked store takes the name");
        let node = writer.node(Node::index(planted));
        node.name_hash = hash::hash_string(".URC");
        node.name_offset = offset;
        node.name_length = length;
        writer.mark_dirty();
    }
    tree.block_modified_for_tests(block, block_index);

    for (action, from, to) in [
        (FileAction::Add, empty.clone(), tree.clone()),
        (FileAction::Delete, tree, empty),
    ] {
        assert_eq!(
            diff_in_order(repository.clone(), from, to).await,
            vec![
                (action, "top".to_string()),
                (action, "top/kept.txt".to_string())
            ],
        );
    }
}

/// A child the filter excludes, and a directory whose stored name is empty, which the read path
/// refuses, are left out with everything below them, and leave the walk's path as their parent's,
/// so the siblings after them are named under it.
#[tokio::test]
async fn siblings_after_an_excluded_or_unnamed_child_are_named_under_their_parent() {
    let repository = null_repository_excluding(&["skipped"]).await;
    let tree = State::new();
    let directory = NodeFlags::NoFlags;

    let top = add_dirty_node(&tree, repository.clone(), ROOT_NODE, "top", directory).await;
    add_dirty_node(&tree, repository.clone(), top, "last.txt", NodeFlags::File).await;
    let unnamed = add_unnamed_dirty_node(&tree, repository.clone(), top, directory).await;
    add_dirty_node(
        &tree,
        repository.clone(),
        unnamed,
        "inner.txt",
        NodeFlags::File,
    )
    .await;
    add_dirty_node(
        &tree,
        repository.clone(),
        top,
        "middle.txt",
        NodeFlags::File,
    )
    .await;
    let skipped = add_dirty_node(&tree, repository.clone(), top, "skipped", directory).await;
    add_dirty_node(
        &tree,
        repository.clone(),
        skipped,
        "hidden.txt",
        NodeFlags::File,
    )
    .await;

    let expected: Vec<_> = ["top", "top/middle.txt", "top/last.txt"]
        .iter()
        .map(|path| (FileAction::Add, path.to_string()))
        .collect();
    assert_emitted_parents_first(
        diff_in_order(repository, State::new(), tree).await,
        &expected,
        "nothing under the excluded directory is emitted, and every sibling keeps the prefix",
    );
}

/// Descent costs a stack entry, not a frame, so a hierarchy a thousand levels deep is emitted
/// whole, in the stack a shallow one takes.
#[tokio::test]
async fn a_deeply_nested_hierarchy_is_emitted_in_full() {
    const DEPTH: usize = 1024;

    let repository = null_repository().await;
    let tree = State::new();

    let mut parent = ROOT_NODE;
    let mut path = RelativePath::new();
    let mut expected = Vec::with_capacity(DEPTH + 1);
    for level in 0..DEPTH {
        let name = format!("d{level}");
        parent = add_dirty_node(&tree, repository.clone(), parent, &name, NodeFlags::NoFlags).await;
        path = path.push_into_buf(&name).freeze();
        expected.push((FileAction::Add, path.as_str().to_string()));
    }
    add_dirty_node(
        &tree,
        repository.clone(),
        parent,
        "leaf.txt",
        NodeFlags::File,
    )
    .await;
    expected.push((
        FileAction::Add,
        path.push_into_buf("leaf.txt").freeze().as_str().to_string(),
    ));

    assert_eq!(
        diff_in_order(repository, State::new(), tree).await,
        expected,
        "every one of the {DEPTH} levels is emitted, and the leaf below them"
    );
}

/// A file metadata block's load and the deprecated name table's load keep the fields of the
/// tree they read rather than the tree, so neither holds a tree across its read.
#[tokio::test]
async fn tree_readers_hold_its_fields_not_the_tree() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository = null_repository().await;
            let state = State::new();

            let block_read = NodeFileMetadataBlockData::read_box_from_immutable_compat(
                repository.clone(),
                Address::default(),
                true,
            );
            let name_table_read = NameTable::deserialize(repository.clone(), Hash::default());
            let load = state.block_file_metadata_load(repository.clone(), 0);
            let name_table = state.nametable_load(repository);

            for (what, future, read) in [
                ("load", size_of_val(&load), size_of_val(&block_read)),
                (
                    "name table load",
                    size_of_val(&name_table),
                    size_of_val(&name_table_read),
                ),
            ] {
                assert!(
                    future < read + size_of::<Tree>(),
                    "the {what} holds {future} bytes over a read of {read}"
                );
            }
        })
        .await;
}

/// Dropping repeats keeps each node once, at the copy that came last.
#[test]
fn dropping_repeats_keeps_the_last_copy_of_each_node() {
    let mut items: Vec<(NodeID, u32)> = (0..300u32).map(|at| ((at * 7) % 61, at)).collect();
    drop_repeated_nodes(&mut items, |&(id, at)| (id, at));
    let ids: Vec<NodeID> = items.iter().map(|&(id, _)| id).collect();
    assert_eq!(ids, (0..61).collect::<Vec<NodeID>>());
    for &(id, at) in &items {
        let last = (0..300u32).rev().find(|at| (at * 7) % 61 == id);
        assert_eq!(Some(at), last, "node {id} must keep its last copy");
    }
}

async fn add_directory(
    state: &State,
    repository: &Arc<RepositoryContext>,
    parent: NodeID,
    name: &str,
) -> NodeID {
    state
        .node_add(repository.clone(), parent, directory(name), name)
        .await
        .expect("adding a directory must succeed")
}

/// An add whose parent is detached after the add checked it, while the add waits for its
/// slot, refuses the publish under the locks: the detached parent gains no child.
#[tokio::test]
async fn an_add_whose_parent_is_detached_before_its_publish_attaches_nothing() {
    let repository = null_repository().await;
    let state = State::new();
    let parent = add_directory(&state, &repository, ROOT_NODE, "parent").await;
    let head = state
        .block(repository.clone(), state.unused_head() as usize)
        .await
        .expect("the block slots come from");
    let mut filler = 0;
    while !head.read().is_full() {
        add_directory(&state, &repository, ROOT_NODE, &format!("f{filler}")).await;
        filler += 1;
    }
    let permit = state.unused.acquire().await.expect("the allocation permit");

    let mut add =
        std::pin::pin!(state.node_add(repository.clone(), parent, directory("child"), "child"));
    assert!(
        futures::poll!(add.as_mut()).is_pending(),
        "the add waits for the allocation permit, past its check of the parent"
    );
    state
        .node_detach(
            repository.clone(),
            parent,
            lore_revision::state::Detach::Always,
        )
        .await
        .expect("the detach");
    drop(permit);
    let added = add.await;

    assert!(
        added.is_err(),
        "an add under a parent detached before its publish must fail, got {added:?}"
    );
    assert_eq!(
        state
            .node(repository.clone(), parent)
            .await
            .expect("the detached parent")
            .child(),
        None,
        "the detached parent must gain no child"
    );
}

/// An attach whose name lookup started from a chain whose head then moves away, gains
/// the attached name as a new child and comes back must see, under its locks, that the
/// chain changed.
#[tokio::test]
async fn an_attach_sees_the_head_it_scanned_from_move_away_and_back() {
    let repository = null_repository().await;
    let state = State::new();
    let parent = add_directory(&state, &repository, ROOT_NODE, "parent").await;
    let other = add_directory(&state, &repository, ROOT_NODE, "other").await;
    let head = add_directory(&state, &repository, parent, "head").await;
    let parent_block = state
        .block(repository.clone(), NodeBlock::index(parent))
        .await
        .expect("the parent's block");
    let (_, scanned) = parent_block.node_with_chain_changes(Node::index(parent));

    state
        .node_reattach(repository.clone(), head, other, "head")
        .await
        .expect("the head moves away");
    state
        .node_attach(repository.clone(), parent, directory("x"), "x")
        .await
        .expect("x attaches");
    state
        .node_reattach(repository.clone(), head, parent, "head")
        .await
        .expect("the head moves back");

    let mut locks = BlockLocks::lock([
        Some((NodeBlock::index(parent), &parent_block)),
        None,
        None,
        None,
    ]);
    assert!(
        !chain_unchanged(&mut locks, parent, &parent_block, scanned),
        "a chain that gained a name since the lookup must not pass as unchanged"
    );
}

/// An absence read from another block than the directory's block an attach locks, as a block
/// evicted and loaded again leaves it, says nothing of the locked block's log: the attach and
/// the reattach find the name by walking, and never attach it twice.
#[tokio::test]
async fn an_absence_read_from_another_block_walks_and_never_attaches_a_duplicate() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let mover = add_directory(&state, &repository, ROOT_NODE, "mover").await;
    let held = add_directory(&state, &repository, dir, "held").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the directory's block");
    // Installed after `held` was attached, so the log names no patch for it.
    let (mark, _) = block.watch_chain(Node::index(dir), None);
    let absent = Absent::new(
        &state,
        mark.seq,
        NodeBlock::new_zeroed(),
        dir,
        hash::hash_string("held"),
    );

    let attached = state
        .node_attach_absent(
            repository.clone(),
            dir,
            directory("held"),
            "held",
            Some(&absent),
        )
        .await
        .expect("the attach");
    assert_eq!(attached, AttachOutcome::Exists(held));
    let moved = state
        .node_reattach_absent(repository.clone(), mover, dir, "held", Some(&absent))
        .await
        .expect("the reattach");
    assert_eq!(moved, AttachOutcome::Exists(held));
    assert_eq!(
        state
            .node_children(repository.clone(), dir)
            .await
            .expect("the directory's children"),
        vec![held]
    );
}

/// The chain steps finds by name have taken on this thread, counting from now on. Left on:
/// tests count at once, and one turning counting off would cut another's count short.
fn counted_steps() -> u64 {
    step_counting::set_chain_step_counting(true);
    step_counting::thread_chain_steps()
}

/// `dir` and `mover` below the root of `state`, `dir`'s block, and the position of `dir`'s log,
/// installed now.
async fn watched_directory(
    state: &State,
    repository: &Arc<RepositoryContext>,
) -> (NodeID, NodeID, Arc<NodeBlock>, u32) {
    let dir = add_directory(state, repository, ROOT_NODE, "dir").await;
    let mover = add_directory(state, repository, ROOT_NODE, "mover").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the directory's block");
    let (mark, _) = block.watch_chain(Node::index(dir), None);
    (dir, mover, block, mark.seq)
}

/// An absence read from the directory's own block is checked against its log under the write
/// locks, with no walk: a name the log shows taken since is held, any other is free.
#[tokio::test]
async fn an_absence_read_from_the_directorys_block_is_checked_against_its_log() {
    let repository = null_repository().await;
    let state = State::new();
    let (dir, mover, block, at) = watched_directory(&state, &repository).await;
    let absent = |name: &str| Absent::new(&state, at, block.clone(), dir, hash::hash_string(name));
    let before = counted_steps();

    let attach = |name: &'static str| {
        let (state, repository, absent) = (&state, repository.clone(), absent(name));
        async move {
            state
                .node_attach_absent(repository, dir, directory(name), name, Some(&absent))
                .await
                .expect("the attach")
        }
    };
    let AttachOutcome::Attached(taken) = attach("taken").await else {
        panic!("the name is free");
    };
    assert_eq!(attach("taken").await, AttachOutcome::Exists(taken));
    assert_eq!(
        state
            .node_reattach_absent(
                repository.clone(),
                mover,
                dir,
                "taken",
                Some(&absent("taken"))
            )
            .await
            .expect("the reattach"),
        AttachOutcome::Exists(taken)
    );
    assert_eq!(
        state
            .node_reattach_absent(
                repository.clone(),
                mover,
                dir,
                "moved",
                Some(&absent("moved"))
            )
            .await
            .expect("the reattach"),
        AttachOutcome::Attached(mover)
    );
    assert_eq!(
        step_counting::thread_chain_steps(),
        before,
        "no find walked the chain"
    );
}

/// An attach that took a slot and then found its name held under the publish's locks hands the
/// slot back.
#[tokio::test]
async fn an_attach_whose_absence_turns_out_held_hands_its_slot_back() {
    let repository = null_repository().await;
    let state = State::new();
    let (dir, _, block, at) = watched_directory(&state, &repository).await;
    let absent = Absent::new(&state, at, block, dir, hash::hash_string("taken"));
    let attach = async || {
        state
            .node_attach_absent(
                repository.clone(),
                dir,
                directory("taken"),
                "taken",
                Some(&absent),
            )
            .await
            .expect("the attach")
    };
    let AttachOutcome::Attached(taken) = attach().await else {
        panic!("the name is free");
    };
    let slots = state
        .block(repository.clone(), NodeBlock::index(taken))
        .await
        .expect("the block slots come from");
    let free = || slots.read().node_block().free_slots();
    let before = free();

    assert_eq!(attach().await, AttachOutcome::Exists(taken));
    assert_eq!(
        free(),
        before,
        "an attach that found its name held must hand its slot back"
    );
}

/// A reattach whose absence the directory's log has moved past finds its name by walking: a
/// name attached among the patches the log no longer holds is held.
#[tokio::test]
async fn a_reattach_whose_absence_left_the_log_walks_and_finds_the_holder() {
    let repository = null_repository().await;
    let state = State::new();
    let (dir, mover, block, at) = watched_directory(&state, &repository).await;
    let absent = Absent::new(&state, at, block.clone(), dir, hash::hash_string("target"));
    let holder = add_directory(&state, &repository, dir, "target").await;
    let capacity = block
        .read()
        .chain_log(Node::index(dir))
        .map_or(0, ChainLog::capacity);
    for i in 0..capacity {
        add_directory(&state, &repository, dir, &format!("d{i}")).await;
    }
    let before = counted_steps();
    let moved = state
        .node_reattach_absent(repository.clone(), mover, dir, "target", Some(&absent))
        .await
        .expect("the reattach");
    assert_eq!(moved, AttachOutcome::Exists(holder));
    assert!(
        step_counting::thread_chain_steps() > before,
        "the reattach walked the chain"
    );
}

/// An absence read from another directory's log in the same block, or for another name, says
/// nothing of this name in this directory: the attach finds it by walking.
#[tokio::test]
async fn an_absence_of_another_directory_or_name_walks() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let other = add_directory(&state, &repository, ROOT_NODE, "other").await;
    let held = add_directory(&state, &repository, dir, "held").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the directories' block");
    assert_eq!(NodeBlock::index(other), NodeBlock::index(dir));
    // Installed after `held` was attached, so `dir`'s log names no patch for it.
    let (dir_mark, _) = block.watch_chain(Node::index(dir), None);
    let (other_mark, _) = block.watch_chain(Node::index(other), None);
    let held_hash = hash::hash_string("held");
    for absent in [
        Absent::new(&state, other_mark.seq, block.clone(), other, held_hash),
        Absent::new(
            &state,
            dir_mark.seq,
            block.clone(),
            dir,
            hash::hash_string("free"),
        ),
    ] {
        let before = counted_steps();
        let attached = state
            .node_attach_absent(
                repository.clone(),
                dir,
                directory("held"),
                "held",
                Some(&absent),
            )
            .await
            .expect("the attach");
        assert_eq!(attached, AttachOutcome::Exists(held), "{absent:?}");
        assert!(
            step_counting::thread_chain_steps() > before,
            "{absent:?}: the attach walked the chain"
        );
    }
}

/// A reattach onto a name the mover itself has taken since the absence moves it in place: the
/// log's attach of the name is the mover's own, not a holder's.
#[tokio::test]
async fn a_reattach_onto_a_name_the_mover_took_since_the_absence_moves_it() {
    let repository = null_repository().await;
    let state = State::new();
    let (dir, mover, block, at) = watched_directory(&state, &repository).await;
    let absent = Absent::new(&state, at, block, dir, hash::hash_string("target"));
    state
        .node_reattach(repository.clone(), mover, dir, "target")
        .await
        .expect("the mover takes the name");
    let before = counted_steps();
    let moved = state
        .node_reattach_absent(repository.clone(), mover, dir, "TARGET", Some(&absent))
        .await
        .expect("the respelling");
    assert_eq!(moved, AttachOutcome::Attached(mover));
    assert_eq!(step_counting::thread_chain_steps(), before, "no walk");
    assert_eq!(
        state
            .node_children(repository.clone(), dir)
            .await
            .expect("the directory's children"),
        vec![mover]
    );
}

/// A node met misparented under two different parents whose change counts happen to be
/// equal is two moves, not a broken chain; met twice under one parent with one count, it
/// is broken.
#[test]
fn chain_attempts_judge_a_misparented_node_per_parent() {
    let misparented = |actual_parent| ChainPosition::Misparented {
        node: 7,
        actual_parent,
        changes: 2,
    };
    let mut attempts = ChainAttempts::default();
    assert!(matches!(attempts.found(10, misparented(20)), Ok(None)));
    assert!(
        matches!(attempts.found(11, misparented(21)), Ok(None)),
        "the same node and count under another parent must be tried again"
    );
    assert!(
        attempts
            .found(11, misparented(21))
            .is_err_and(|error| error.is_invalid_node_hierarchy()),
        "the same node and count under the same parent twice running is broken"
    );
}

/// Attempts that all missed their node under one parent judge it missing from that chain, a
/// broken hierarchy; attempts that did not all miss it there ran out to churn, `SlowDown`.
#[tokio::test]
async fn chain_attempts_out_of_tries_tell_a_node_missing_from_its_chain_from_churn() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let other = add_directory(&state, &repository, ROOT_NODE, "other").await;
    let run = async |positions: &dyn Fn(u32) -> (NodeID, ChainPosition)| {
        let mut attempts = ChainAttempts::default();
        for attempt in 0..CHAIN_CHANGE_ATTEMPTS {
            let (parent, position) = positions(attempt);
            assert!(matches!(attempts.found(parent, position), Ok(None)));
        }
        attempts.exhausted(&state, &repository, 7).await
    };

    let missing = run(&|_| (dir, ChainPosition::Missing)).await;
    assert!(
        missing.is_internal(),
        "a node every attempt missed under one parent is missing from its chain, got \
         {missing:?}"
    );
    let moved = run(&|attempt| {
        let parent = if attempt == 0 { other } else { dir };
        (parent, ChainPosition::Missing)
    })
    .await;
    assert!(
        moved.is_slow_down(),
        "a node missed under two parents is churn, got {moved:?}"
    );
    let moving = run(&|attempt| {
        let position = if attempt == CHAIN_CHANGE_ATTEMPTS - 1 {
            ChainPosition::Moving
        } else {
            ChainPosition::Missing
        };
        (dir, position)
    })
    .await;
    assert!(
        moving.is_slow_down(),
        "a node met moving on the last attempt is churn, got {moving:?}"
    );
}

/// Keeping the last copy in walk order leaves each node once, at its highest index, in
/// the order of those indices.
#[test]
fn keeping_the_last_copy_in_walk_order_restores_walk_order() {
    let mut items: Vec<(NodeID, u32, char)> = vec![
        (7, 0, 'a'),
        (3, 1, 'b'),
        (9, 2, 'c'),
        (3, 3, 'd'),
        (5, 4, 'e'),
        (7, 5, 'f'),
        (9, 6, 'g'),
        (5, 7, 'h'),
    ];
    keep_last_in_walk_order(&mut items, |&(id, index, _)| (id, index));
    assert_eq!(
        items,
        vec![(3, 3, 'd'), (7, 5, 'f'), (9, 6, 'g'), (5, 7, 'h')]
    );
}

/// A find through blocks in memory that meets a node chained in its directory but naming
/// another as its parent, twice with no change between, answers a broken hierarchy, as a find
/// reading blocks does, rather than walking on past it.
#[tokio::test]
async fn a_resident_find_meeting_a_broken_chain_answers_as_a_find_reading_blocks() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let other = add_directory(&state, &repository, ROOT_NODE, "other").await;
    add_directory(&state, &repository, dir, "b").await;
    let broken = add_directory(&state, &repository, dir, "x").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the directory's block");
    assert_eq!(
        block.node_with_chain_changes(Node::index(dir)).0.child(),
        Some(broken),
        "x heads the chain, before b"
    );
    block.write_for_tests().node(Node::index(broken)).parent = other;

    let read = state
        .find_subnode(repository.clone(), dir, hash::hash_string("b"))
        .await;
    let resident = state.find_subnode_resident(dir, hash::hash_string("b"));

    assert!(
        read.is_err_and(|error| error.is_invalid_node_hierarchy()),
        "a find reading blocks answers a broken hierarchy"
    );
    assert!(
        resident.is_err_and(|error| error.is_invalid_node_hierarchy()),
        "a resident find answers a broken hierarchy"
    );
}

/// A walk that meets a node moved out of its directory, moved back in and moved out
/// again, one move per pass, restarts each time rather than taking the node for a
/// broken chain: the move back in counts as a change between the two passes.
#[tokio::test]
async fn a_walk_meeting_a_node_moved_out_back_in_and_out_again_restarts() {
    let repository = null_repository().await;
    let state = State::new();
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let other = add_directory(&state, &repository, ROOT_NODE, "other").await;
    add_directory(&state, &repository, dir, "a").await;
    let y = add_directory(&state, &repository, dir, "y").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the parent's block");
    let (parent, changes) = block.node_with_chain_changes(Node::index(dir));
    assert_eq!(parent.child(), Some(y));
    let mut walk = ChainWalk::new(dir, block, changes);

    let move_y = async |into: NodeID| {
        state
            .node_reattach(repository.clone(), y, into, "y")
            .await
            .expect("the move must succeed");
        state.node(repository.clone(), y).await.expect("y")
    };
    let moved_out = move_y(other).await;
    assert_eq!(
        walk.step(y, &moved_out).expect("first pass"),
        ChainStep::Restart
    );
    move_y(dir).await;
    assert_eq!(walk.head_again(), Some(y));
    let moved_out_again = move_y(other).await;
    assert_eq!(
        walk.step(y, &moved_out_again)
            .expect("a node moved back in between two passes is no broken chain"),
        ChainStep::Restart
    );
}

/// A walk from a parent read before its head moved to another directory restarts from
/// the current head and visits every remaining child.
#[tokio::test]
async fn walk_children_restarts_past_a_child_moved_away() {
    let repository = null_repository().await;
    let state = State::new();
    let elsewhere = add_directory(&state, &repository, ROOT_NODE, "elsewhere").await;
    let dir = add_directory(&state, &repository, ROOT_NODE, "dir").await;
    let a = add_directory(&state, &repository, dir, "a").await;
    let head = add_directory(&state, &repository, dir, "head").await;
    let block = state
        .block(repository.clone(), NodeBlock::index(dir))
        .await
        .expect("the parent's block");
    let (stale, changes) = block.node_with_chain_changes(Node::index(dir));
    state
        .node_reattach(repository.clone(), head, elsewhere, "head")
        .await
        .expect("the head moves away");

    let mut visited = Vec::new();
    let walked = state
        .walk_children(
            repository.clone(),
            stale.child(),
            ChainWalk::new(dir, block, changes),
            None,
            |id, _| {
                visited.push(id);
                None::<()>
            },
        )
        .await
        .expect("the walk must restart, not fail");
    assert_eq!(visited, vec![a]);
    assert!(walked.may_repeat, "a restarted walk may repeat");
}

/// Realizes the sync from `from` to `to` over the working tree `repository` reads, listing a
/// directory deleted as a whole as one change, without verifying it first.
async fn realize_with_subtrees(
    repository: Arc<RepositoryContext>,
    from: Arc<State>,
    to: Arc<State>,
) -> Result<(), lore_revision::revision::sync::SyncError> {
    let (changes, subtrees) = diff_collect_subtrees(
        repository.clone(),
        from,
        repository.clone(),
        to,
        lore_revision::state::diff::DiffFlags::empty(),
        FilterMode::Full,
    )
    .await
    .expect("the diff listing subtrees");
    let operation = repository
        .file_system()
        .begin_operation()
        .await
        .expect("an operation over the working tree");
    lore_revision::fs::realize::realize_changes(
        repository,
        operation,
        Arc::new(changes),
        &[],
        Some(subtrees),
        None,
        false,
        None, /* Not a merge */
        Some(&lore_revision::fs::realize::EmptiedDirectories::Excluded),
        false,
        Arc::default(),
    )
    .await
}

/// Of two files below a deleted directory sharing a file identity with an add, the delete phase
/// removes the one no move pairs with the add, though the expansion skips it as listed on its own,
/// and leaves the move's source and the directory holding it for the move.
#[tokio::test]
#[allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.
async fn a_listed_file_below_a_deleted_directory_that_no_move_pairs_is_deleted() {
    let temp = lore_base::test_util::TempDir::new("lore-unpaired-claimed-delete-");
    let repository = crate::repository::test_helpers::working_tree_repository(temp.path()).await;
    let from = State::new();
    let to = State::new();
    let directory = NodeFlags::NoFlags;
    let new = add_dirty_node(&to, repository.clone(), ROOT_NODE, "new", directory).await;
    add_identified_file(&to, repository.clone(), new, "arrived.txt", 7).await;
    let gone = add_dirty_node(&from, repository.clone(), ROOT_NODE, "gone", directory).await;
    add_identified_file(&from, repository.clone(), gone, "one.txt", 7).await;
    add_identified_file(&from, repository.clone(), gone, "two.txt", 7).await;
    std::fs::create_dir_all(temp.child("gone")).expect("create the directory");
    for name in ["one.txt", "two.txt"] {
        std::fs::write(temp.child("gone").join(name), b"twin").expect("write a twin");
    }

    let deletes = async {
        let (changes, subtrees) = diff_collect_subtrees(
            repository.clone(),
            from,
            repository.clone(),
            to,
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        let source = changes
            .iter()
            .find_map(|change| {
                change
                    .move_source()
                    .map(|source| source.as_str().to_string())
            })
            .expect("one twin is the move");
        let context = Arc::new(lore_revision::fs::realize::DeleteContext {
            repository: repository.clone(),
            operation: repository
                .file_system()
                .begin_operation()
                .await
                .expect("an operation over the working tree"),
            state_stage: None,
            dry_run: false,
            merge_current: None,
            stats: Arc::default(),
            cancellation: lore_revision::runtime::CancellationCheck::current(),
        });
        let deleted = lore_revision::fs::realize::realize_changes_delete(
            &context,
            &changes,
            &[],
            Some(&subtrees),
        )
        .await;
        (source, deleted)
    };
    let (source, deleted) = LORE_CONTEXT.scope(setup_test_execution(), deletes).await;

    let kept = deleted.expect("the deletes");
    let unpaired = if source == "gone/one.txt" {
        "gone/two.txt"
    } else {
        "gone/one.txt"
    };
    assert!(
        !temp.child(unpaired).exists(),
        "the twin no move pairs is deleted"
    );
    assert!(
        temp.child(&source).exists(),
        "the move's source stays for the move"
    );
    assert_eq!(
        kept.iter()
            .map(|change| change.path().as_str().to_string())
            .collect::<Vec<_>>(),
        vec!["gone".to_string()],
        "the directory holding the move's source is kept for the move"
    );
}

/// A revision of `repository` tracking `files` and the directories leading to them, stored, which
/// a link can pin.
async fn linked_revision(repository: &Arc<RepositoryContext>, files: &[&str]) -> Hash {
    let linked = State::new();
    let mut directories: std::collections::HashMap<String, NodeID> =
        std::collections::HashMap::new();
    for file in files {
        let (parents, name) = file.rsplit_once('/').unwrap_or(("", file));
        let mut parent = ROOT_NODE;
        let mut walked = String::new();
        for directory in parents.split('/').filter(|part| !part.is_empty()) {
            walked.push_str(directory);
            walked.push('/');
            if let Some(&node) = directories.get(&walked) {
                parent = node;
                continue;
            }
            parent = add_dirty_node(
                &linked,
                repository.clone(),
                parent,
                directory,
                NodeFlags::NoFlags,
            )
            .await;
            directories.insert(walked.clone(), parent);
        }
        add_dirty_node(&linked, repository.clone(), parent, name, NodeFlags::File).await;
    }
    linked.set_revision_number(1);
    let token = repository
        .try_write_token()
        .expect("a working tree repository carries a write token");
    linked
        .serialize(repository.clone(), token)
        .await
        .expect("storing the linked revision")
}

/// Realizes the delete of `gone/sub/mounted`, a link below the directory `gone` deleted as a
/// whole, over a working tree holding `files` below the mount. Where `opens`, the link pins a
/// revision of the repository tracking `files`, mounted at its root; otherwise its revision cannot
/// be opened.
#[allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.
async fn realize_link_below_deleted_directory(
    temp: &lore_base::test_util::TempDir,
    files: &[&str],
    opens: bool,
) {
    let repository = crate::repository::test_helpers::working_tree_repository(temp.path()).await;
    let from = State::new();
    let to = State::new();
    let gone = add_dirty_node(
        &from,
        repository.clone(),
        ROOT_NODE,
        "gone",
        NodeFlags::NoFlags,
    )
    .await;
    let sub = add_dirty_node(&from, repository.clone(), gone, "sub", NodeFlags::NoFlags).await;
    let mut link = dirty_node("mounted", NodeFlags::Link);
    if opens {
        link.address = Address {
            hash: linked_revision(&repository, files).await,
            context: repository.id.into(),
        };
    }
    from.node_add(repository.clone(), sub, link, "mounted")
        .await
        .expect("adding the link");
    std::fs::create_dir_all(temp.child("gone/sub/mounted")).expect("create the mount");
    for file in files {
        let path = temp.child("gone/sub/mounted").join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create its directory");
        std::fs::write(path, b"linked").expect("write a file in the mount");
    }

    LORE_CONTEXT
        .scope(
            setup_test_execution(),
            realize_with_subtrees(repository, from, to),
        )
        .await
        .expect("the realize");
}

/// An empty mount of a link below a deleted directory goes, and the directories above it with it.
#[tokio::test]
async fn a_link_below_a_deleted_directory_goes_with_its_mount() {
    let temp = lore_base::test_util::TempDir::new("lore-link-below-deleted-");

    realize_link_below_deleted_directory(&temp, &[], false).await;

    assert!(
        !temp.child("gone").exists(),
        "the mount and the directories above it are gone"
    );
}

/// The mount of a link below a deleted directory whose revision opens goes with every file and
/// directory the link tracks there, and the directories above it with it.
#[tokio::test]
async fn a_link_below_a_deleted_directory_goes_with_all_its_mount_tracks() {
    let temp = lore_base::test_util::TempDir::new("lore-link-below-deleted-");

    realize_link_below_deleted_directory(
        &temp,
        &["inner/file.txt", "inner/deeper/other.txt"],
        true,
    )
    .await;

    assert!(
        !temp.child("gone").exists(),
        "the mount, what it held, and the directories above it are gone"
    );
}

/// The mount of a link below a deleted directory whose revision cannot be opened keeps what it
/// holds, as removing the mount of any such link does, and so do the directories leading to it.
#[tokio::test]
async fn a_link_below_a_deleted_directory_keeps_what_an_unopened_mount_holds() {
    let temp = lore_base::test_util::TempDir::new("lore-link-below-deleted-");

    realize_link_below_deleted_directory(&temp, &["inner/file.txt"], false).await;

    assert!(
        temp.child("gone/sub/mounted/inner/file.txt").exists(),
        "the file the mount holds stays"
    );
}

#[tokio::test]
async fn a_node_link_crosses_a_link_where_its_repository_or_revision_differs() {
    with_state(|repository, state| async move {
        state.set_revision(Hash::from([1; 32]));
        let link = |node, repository, revision: u8| NodeLink {
            node,
            repository,
            revision: Hash::from([revision; 32]),
        };
        let own = repository.id;
        let other = RepositoryId::from([9; 16]);

        assert!(!link(1, own, 1).crosses_link(&repository, &state));
        assert!(!link(ROOT_NODE, own, 1).crosses_link(&repository, &state));
        assert!(link(1, other, 1).crosses_link(&repository, &state));
        assert!(link(1, own, 2).crosses_link(&repository, &state));
        assert!(link(ROOT_NODE, other, 1).crosses_link(&repository, &state));
        assert!(!NodeLink::invalid().crosses_link(&repository, &state));
    })
    .await;
}

/// A merge an earlier build started wrote rollback rows only, and has to stay finishable or
/// abortable after an upgrade.
#[test]
fn link_merge_state_written_by_an_earlier_build_reads_as_rollback_rows() {
    use lore_revision::state::LinkMergeEntryV0;
    use lore_revision::state::LinkMergeState;
    use lore_revision::state::LinkReference;
    use lore_revision::state::parse_link_merge_state;
    use zerocopy::IntoBytes;

    let base = LinkReference {
        signature: Hash::from([7u8; 32]),
        local_node: 3,
        ..Default::default()
    };
    let mut raw = LinkMergeState {
        count: 1,
        version: 0,
    }
    .as_bytes()
    .to_vec();
    raw.extend_from_slice(
        LinkMergeEntryV0 {
            local_node: 3,
            reserved: 0,
            base,
        }
        .as_bytes(),
    );

    let entries = parse_link_merge_state(&raw).expect("an earlier layout should be readable");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].local_node, 3);
    assert_eq!(entries[0].base.signature(), Hash::from([7u8; 32]));
    assert!(
        !entries[0].is_conflict(),
        "an earlier layout holds rollback rows only"
    );
}

/// Builds before link merge state was written refuse any format above `LowerCaseHash`, so a
/// staged state holding it has to be written above that, and a committed one must not be.
#[test]
fn only_a_state_holding_link_merge_state_is_written_in_a_format_earlier_builds_refuse() {
    use lore_revision::state::StateData;
    use lore_revision::state::StateFormat;

    let committed = StateData::default();
    assert_eq!(
        committed.format_to_write(),
        StateFormat::LowerCaseHash as u32
    );

    let staged = StateData::default().with_link_merge_hash(Hash::from([1u8; 32]));
    assert_eq!(staged.format_to_write(), StateFormat::LinkMergeState as u32);
}

/// Writing no link merge rows clears the link merge state, so the state holds no merge rather than
/// an empty list of rows.
#[tokio::test]
async fn writing_no_link_merge_rows_clears_the_link_merge_state() {
    let repository = null_repository().await;
    let state = State::new();
    state
        .serialize_link_merge_state(repository.clone(), &[LinkMergeEntry::default()])
        .await
        .expect("a row is written");
    assert!(!state.link_merge_hash().is_zero());

    state
        .serialize_link_merge_state(repository.clone(), &[])
        .await
        .expect("no rows are written");
    assert!(
        state.link_merge_hash().is_zero(),
        "no rows leave no link merge state"
    );
    assert!(
        state
            .deserialize_link_merge_state(repository)
            .await
            .expect("the rows read")
            .is_empty()
    );
}

/// A row is compared and carried by the branch it resolves to, read under its own parent's branch:
/// an auto-following row on its parent's branch names that branch whether it stores it or zero,
/// and a fixed row names its branch on any parent.
#[test]
fn link_rows_compare_and_carry_under_their_own_parent_branch() {
    use lore_revision::state::LinkReference;

    let main = BranchId::from([1; 16]);
    let feature = BranchId::from([2; 16]);
    let other = BranchId::from([3; 16]);
    let row = |branch, flags: LinkFlags| LinkReference {
        branch,
        signature: Hash::from([9u8; 32]),
        flags: flags.into(),
        ..Default::default()
    };

    let tracking = row(BranchId::default(), LinkFlags::NoFlags);
    assert!(row(main, LinkFlags::NoFlags).same_row(main, &tracking, feature));
    assert!(row(feature, LinkFlags::NoFlags).same_row(
        feature,
        &row(main, LinkFlags::NoFlags),
        main
    ));
    assert!(!row(other, LinkFlags::NoFlags).same_row(feature, &tracking, main));

    let fixed = row(main, LinkFlags::DisableAutoFollow);
    assert!(fixed.same_row(main, &fixed, feature));
    assert!(!fixed.same_row(main, &row(main, LinkFlags::NoFlags), main));

    assert_eq!(
        row(feature, LinkFlags::NoFlags)
            .carried(feature, main)
            .branch(),
        BranchId::default()
    );
    assert_eq!(
        row(other, LinkFlags::NoFlags)
            .carried(feature, main)
            .branch(),
        other
    );
    assert_eq!(fixed.carried(main, feature).branch(), main);
}

/// A link merge state that is short of the rows its header counts, or of a layout or a resolution
/// this build doesn't know, is refused rather than read as fewer rows, which would let a commit through.
#[test]
fn link_merge_state_short_of_its_rows_or_of_an_unknown_layout_is_refused() {
    use lore_revision::state::LinkMergeEntry;
    use lore_revision::state::LinkMergeState;
    use lore_revision::state::parse_link_merge_state;
    use zerocopy::IntoBytes;

    let header = |count, version| LinkMergeState { count, version }.as_bytes().to_vec();
    let mut one_row = header(2, 1);
    one_row.extend_from_slice(LinkMergeEntry::default().as_bytes());
    assert!(parse_link_merge_state(&one_row).is_err());

    assert!(parse_link_merge_state(&header(0, 2)).is_err());
    assert!(parse_link_merge_state(&[0u8; 4]).is_err());

    let mut unknown_resolution = header(1, 1);
    unknown_resolution.extend_from_slice(
        LinkMergeEntry {
            resolution: 4,
            ..Default::default()
        }
        .as_bytes(),
    );
    assert!(parse_link_merge_state(&unknown_resolution).is_err());

    let mut two_rows = header(2, 1);
    two_rows.extend_from_slice(LinkMergeEntry::default().as_bytes());
    two_rows.extend_from_slice(LinkMergeEntry::default().as_bytes());
    assert_eq!(
        parse_link_merge_state(&two_rows)
            .map(|rows| rows.len())
            .ok(),
        Some(2)
    );
}

/// A recovery that asks the remote whether it holds an address as a list writes the fragment the
/// remote describes to the local store as an entry without its payload, marked durable, so a later
/// write of the list uploads nothing.
#[tokio::test]
async fn a_remote_list_check_writes_the_fragment_as_an_entry_without_its_payload() {
    use lore_base::error::Disconnected;
    use lore_revision::repository::RemoteState;
    use lore_revision::test_util::context_with_state;
    use lore_revision::util::request_tracker::StoreRequestTracker;
    use lore_storage::Fragment;
    use lore_storage::FragmentFlags;
    use lore_storage::FragmentReference;
    use lore_storage::store_types::StoreMatch;
    use lore_transport::ProtocolError;

    use crate::immutable::session_tests::under_execution_context;

    let repository =
        context_with_state(RemoteState::Failed(ProtocolError::from(Disconnected))).await;
    let size_payload = 2 * size_of::<FragmentReference>();
    let payload = Bytes::from(vec![0x5au8; size_payload]);
    let address = Address {
        hash: hash::hash_slice(&payload),
        context: Context::from([0x5au8; 16]),
    };
    let fragment = Fragment {
        flags: FragmentFlags::PayloadFragmented.bits(),
        size_payload: size_payload as u32,
        size_content: 2 * 4096,
    };
    lore_storage::test_util::serve_remote(address, fragment, payload);

    let tracker = StoreRequestTracker::default();
    let lists = under_execution_context(|| {
        lore_revision::state::remote_lists_fragments(&repository, address, &tracker)
    })
    .await;
    let held = repository
        .immutable_store()
        .get_metadata(repository.id, address)
        .await
        .expect("the local metadata");

    assert_eq!(
        lists.expect("the remote answers"),
        Some(true),
        "the remote lists the address"
    );
    assert_eq!(
        (
            held.match_made,
            held.fragment.flags & FragmentFlags::PayloadStored.bits()
        ),
        (
            StoreMatch::MatchFull,
            FragmentFlags::PayloadStoredDurable.bits()
        )
    );
}

/// A cancelled call asks the remote nothing, and answers that it cannot tell whether the remote
/// holds an address as a list, rather than that the remote does not.
#[tokio::test]
async fn a_cancelled_remote_list_check_answers_nothing() {
    use lore_base::error::Disconnected;
    use lore_revision::repository::RemoteState;
    use lore_revision::runtime::Cancellation;
    use lore_revision::test_util::context_with_state;
    use lore_revision::util::request_tracker::StoreRequestTracker;
    use lore_transport::ProtocolError;

    let repository =
        context_with_state(RemoteState::Failed(ProtocolError::from(Disconnected))).await;
    let address = Address::zero_context_hash(hash::hash_slice(b"a list the remote holds"));
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled = Arc::new(
        lore_revision::interface::ExecutionContext::new_client(
            lore_revision::interface::LoreGlobalArgs::default(),
            lore_revision::relay::EventDispatcher::no_dispatch(),
        )
        .with_cancellation(cancellation),
    );
    let tracker = StoreRequestTracker::default();
    let lists = LORE_CONTEXT
        .scope(
            cancelled,
            lore_revision::state::remote_lists_fragments(&repository, address, &tracker),
        )
        .await;

    assert_eq!(lists.expect("a cancelled check fails nothing"), None);
    assert_eq!(tracker.lookups(), 0);
}

/// Whether the working tree holds a symbolic link or a special file at `path`
/// ([`holds_untracked_kind`]), asserting that [`UntrackedKinds`] read from the parent answers alike.
async fn untracked_kind_at(operation: &InstanceWriteOperationImpl, path: &str) -> Option<bool> {
    let path = RelativePath::new_from_initial_path(path).expect("a relative path");
    let streamed = holds_untracked_kind(operation.read_operation(), &path).await;
    let kept = UntrackedKinds::read(operation.read_operation(), &path.parent_path())
        .await
        .map(|kinds| kinds.holds(path.name(), path.name_lowercase()));
    assert_eq!(kept, streamed, "{path}: UntrackedKinds answers otherwise");
    streamed
}

/// A symbolic link is found at a path from the listing of its parent by a name that folds to the
/// path's as paths fold names, a letter outside ASCII included, and a parent the working tree lacks
/// answers nothing ([`untracked_kind_at`]).
#[cfg(unix)]
#[tokio::test]
async fn a_symbolic_link_is_found_by_its_name_folded_as_paths_fold_names() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-symbolic-link-");
    let repository = working_tree_repository(dir.path()).await;
    std::os::unix::fs::symlink("missing", dir.path().join("\u{e4}")).expect("a symbolic link");
    let operation = working_operation(&repository).await;
    crate::helper::in_execution(async {
        let held = async |path: &str| untracked_kind_at(&operation, path).await;
        assert_eq!(
            held("\u{c4}").await,
            Some(true),
            "the symbolic link by another case"
        );
        assert_eq!(
            held("\u{e4}").await,
            Some(true),
            "the symbolic link by its own name"
        );
        assert_eq!(held("a").await, Some(false), "no entry of that name");
        assert_eq!(
            held("missing/a").await,
            None,
            "a parent the working tree lacks"
        );
    })
    .await;
}

/// On a file system that tells case apart, the entry of a path's own name decides whether it is a
/// symbolic link: a directory beside a symbolic link whose name differs in case alone is not taken
/// for the link, and the link is still found by its own name; a name of neither entry's spelling
/// folds to the link ([`untracked_kind_at`]).
#[cfg(unix)]
#[tokio::test]
async fn an_entry_of_the_paths_own_name_decides_over_a_symbolic_link_of_another_case() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-own-name-");
    if crate::helper::case_insensitive(dir.path()) {
        return;
    }
    let repository = working_tree_repository(dir.path()).await;
    std::fs::create_dir(dir.path().join("O")).expect("a directory");
    std::os::unix::fs::symlink("missing", dir.path().join("o")).expect("a symbolic link");
    std::fs::create_dir(dir.path().join("Ab")).expect("a directory");
    std::os::unix::fs::symlink("missing", dir.path().join("ab")).expect("a symbolic link");
    let operation = working_operation(&repository).await;
    crate::helper::in_execution(async {
        let held = async |path: &str| untracked_kind_at(&operation, path).await;
        assert_eq!(held("O").await, Some(false), "the directory");
        assert_eq!(held("o").await, Some(true), "the symbolic link");
        assert_eq!(held("Ab").await, Some(false), "the other directory");
        assert_eq!(held("ab").await, Some(true), "the other symbolic link");
        assert_eq!(
            held("AB").await,
            Some(true),
            "the other symbolic link by another case"
        );
    })
    .await;
}

/// A link whose revision cannot be opened answers for nothing in its mount, so a mount holding a
/// file, or a file standing in its place, holds what cannot be told from local work, and an
/// absent or empty one holds nothing.
#[tokio::test]
async fn a_mount_whose_linked_revision_cannot_be_opened_holds_unknown_work() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let mount = RelativePathBuf::new().push_and_freeze("vendor");
    let mount_work = async || {
        let operation = working_operation(&repository).await;
        LORE_CONTEXT
            .scope(
                setup_test_execution(),
                link_mount_work(operation.read_operation(), None, &mount, false, |_| false),
            )
            .await
            .expect("an unopened link still answers for its mount")
    };

    assert_eq!(
        mount_work().await.unknown,
        None,
        "an absent mount holds nothing"
    );

    let file = write_working_file(&repository, "vendor", b"local").await;
    assert_eq!(
        mount_work()
            .await
            .unknown
            .as_ref()
            .map(RelativePath::as_str),
        Some("vendor"),
        "a file in place of the mount holds unknown work"
    );
    lore_io::IoDriver::global()
        .remove_file(
            file.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
        )
        .await
        .expect("remove working file");

    std::fs::create_dir_all(dir.path().join("vendor")).expect("create the mount");
    assert_eq!(
        mount_work().await.unknown,
        None,
        "an empty mount holds nothing"
    );
    write_working_file(&repository, "vendor/linked.txt", b"linked").await;
    assert_eq!(
        mount_work()
            .await
            .unknown
            .as_ref()
            .map(RelativePath::as_str),
        Some("vendor"),
        "a mount holding a file holds unknown work"
    );
}

/// The files a refusal names are the first in path order, however the walk meets them, and a
/// caller keeping every modified file has them all in that order.
#[tokio::test]
async fn a_mount_names_its_modified_files_in_path_order() {
    let dir = lore_base::test_util::TempDir::new("lore-state-test-");
    let repository = working_tree_repository(dir.path()).await;
    let mount = RelativePathBuf::new().push_and_freeze("vendor");
    let names = ["e.txt", "b.txt", "d.txt", "a.txt", "c.txt"];
    let linked = State::new();
    let vendor = add(
        &linked,
        &repository,
        ROOT_NODE,
        directory("vendor"),
        "vendor",
    )
    .await;
    std::fs::create_dir_all(dir.path().join("vendor")).expect("create the mount");
    for name in names {
        let node = Node {
            flags: NodeFlags::File.bits(),
            name_hash: hash::hash_string(name),
            ..content_node(b"linked")
        };
        add(&linked, &repository, vendor, node, name).await;
        write_working_file(&repository, &format!("vendor/{name}"), b"edited locally").await;
    }
    let mount_work = async |names_all| {
        let operation = working_operation(&repository).await;
        let work = LORE_CONTEXT
            .scope(
                setup_test_execution(),
                link_mount_work(
                    operation.read_operation(),
                    Some((vendor, (repository.clone(), linked.clone()))),
                    &mount,
                    names_all,
                    |_| false,
                ),
            )
            .await
            .expect("the mount compares with its link");
        let named: Vec<String> = work
            .modified
            .iter()
            .map(|path| path.as_str().to_string())
            .collect();
        (named, work.modified_count)
    };

    assert_eq!(
        mount_work(false).await,
        (
            vec![
                "vendor/a.txt".to_string(),
                "vendor/b.txt".to_string(),
                "vendor/c.txt".to_string(),
            ],
            names.len()
        ),
        "a refusal holds only the first files by path"
    );
    let mut all: Vec<String> = names.iter().map(|name| format!("vendor/{name}")).collect();
    all.sort();
    assert_eq!(mount_work(true).await, (all, names.len()));
}

/// A committed save refuses the mounts of a repository it changed pinning different revisions.
#[tokio::test]
async fn a_committed_save_refuses_a_changed_repository_whose_mounts_disagree() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use crate::helper::in_memory;

            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            state
                .link_update(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(2),
                    a,
                )
                .await
                .expect("moving one mount");

            let refused = state
                .serialize_committed(repository, &in_memory::token())
                .await
                .expect_err("the mounts pin different revisions");

            assert!(refused.is_link_pins_diverge(), "{refused:?}");
        })
        .await;
}

/// A committed save keeps a revision whose mounts of a repository it doesn't change disagree.
#[tokio::test]
async fn a_committed_save_keeps_the_disagreeing_mounts_of_a_repository_it_leaves() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use crate::helper::in_memory;

            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            state
                .link_update(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(2),
                    a,
                )
                .await
                .expect("moving one mount");
            let diverged = state
                .serialize(repository.clone(), &in_memory::token())
                .await
                .expect("a staged save takes mounts at different revisions");
            let state = in_memory::revision_state(&repository, diverged).await;
            let other = RepositoryId::from(uuid::Uuid::now_v7());
            let node = in_memory::add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::link_node("c", other, Hash::from_u64(3)),
                "c",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    other,
                    BranchId::default(),
                    Hash::from_u64(3),
                    node,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering another repository");

            let committed = state
                .serialize_committed(repository.clone(), &in_memory::token())
                .await
                .expect("the disagreeing repository is not one the save changed");

            let pins: Vec<_> = in_memory::revision_state(&repository, committed)
                .await
                .link_list(repository)
                .await
                .expect("reading the registry")
                .into_iter()
                .filter(|row| row.repository() == linked)
                .map(|row| row.signature())
                .collect();
            assert_eq!(pins, [Hash::from_u64(2), Hash::from_u64(1)]);
        })
        .await;
}

/// A committed save keeps the disagreeing mounts of a repository it only removes a mount of.
#[tokio::test]
async fn a_committed_save_keeps_the_disagreeing_mounts_of_a_repository_it_removes_a_mount_of() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use crate::helper::in_memory;

            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let c = in_memory::add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::link_node("c", linked, Hash::from_u64(1)),
                "c",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(1),
                    c,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering a third mount");
            state
                .link_update(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(2),
                    a,
                )
                .await
                .expect("moving one mount");
            let diverged = state
                .serialize(repository.clone(), &in_memory::token())
                .await
                .expect("a staged save takes mounts at different revisions");
            let state = in_memory::revision_state(&repository, diverged).await;
            state
                .link_remove(repository.clone(), linked, c)
                .await
                .expect("removing the third mount");
            in_memory::add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::file("x.txt"),
                "x.txt",
            )
            .await;

            let committed = state
                .serialize_committed(repository.clone(), &in_memory::token())
                .await
                .expect("removing a mount changes none of the others");

            let pins: Vec<_> = in_memory::revision_state(&repository, committed)
                .await
                .link_list(repository)
                .await
                .expect("reading the registry")
                .into_iter()
                .map(|row| row.signature())
                .collect();
            assert_eq!(pins, [Hash::from_u64(2), Hash::from_u64(1)]);
        })
        .await;
}

/// A staged save takes the mounts of a repository at different revisions, and refuses them on
/// different branches or with different flags.
#[tokio::test]
async fn a_staged_save_refuses_mounts_of_a_repository_on_different_branches_or_flags() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use crate::helper::in_memory;

            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let save = async |state: &Arc<State>| {
                state
                    .serialize(repository.clone(), &in_memory::token())
                    .await
            };

            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            state
                .link_update(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(2),
                    a,
                )
                .await
                .expect("moving one mount");
            save(&state)
                .await
                .expect("a staged save takes mounts at different revisions");

            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            state
                .link_update(
                    repository.clone(),
                    linked,
                    Context::from(uuid::Uuid::now_v7()),
                    Hash::from_u64(1),
                    a,
                )
                .await
                .expect("moving one mount to another branch");
            let refused = save(&state)
                .await
                .expect_err("the mounts follow other branches");
            assert!(refused.is_link_pins_diverge(), "{refused:?}");

            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let row = state
                .link_find(repository.clone(), linked, a)
                .await
                .expect("finding the mount's row");
            state
                .link_replace(
                    repository.clone(),
                    LinkReference {
                        flags: LinkFlags::DisableAutoFollow.bits(),
                        ..row
                    },
                )
                .await
                .expect("changing one mount's flags");
            let refused = save(&state)
                .await
                .expect_err("the mounts carry other flags");
            assert!(refused.is_link_pins_diverge(), "{refused:?}");
        })
        .await;
}

/// A fragment collection refuses a revision whose metadata holds a key twice, under a known type
/// tag or one no build knows, whether it keeps every fragment or only those not stored durably,
/// and collects the revision once the metadata holds each key once.
#[tokio::test]
async fn a_collection_refuses_revision_metadata_holding_a_key_twice() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use lore_revision::metadata::Metadata;
            use lore_revision::metadata::MetadataType;
            use lore_revision::util::request_tracker::StoreRequestTracker;

            use crate::helper::in_memory;

            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let parent = State::new();
            parent
                .serialize(repository.clone(), &in_memory::token())
                .await
                .expect("saving the parent");
            let collect = async |metadata: &Metadata, ignore_durably_stored: bool| {
                let state = State::new();
                state.set_metadata_hash(
                    metadata
                        .serialize(repository.clone())
                        .await
                        .expect("saving the metadata"),
                );
                state
                    .serialize(repository.clone(), &in_memory::token())
                    .await
                    .expect("saving the revision");
                collect_new_fragments(
                    repository.clone(),
                    parent.clone(),
                    state,
                    ignore_durably_stored,
                    Arc::new(StoreRequestTracker::default()),
                )
                .await
            };

            let mut single = Metadata::new();
            single.set_string("custom", "a").expect("setting the key");
            for ignore_durably_stored in [false, true] {
                collect(&single, ignore_durably_stored)
                    .await
                    .expect("metadata holding each key once is collected");
                for tag in [MetadataType::String as u32, 99] {
                    let mut doubled = single.clone();
                    doubled.append_raw_entry(b"custom", b"b", tag);
                    let refused = collect(&doubled, ignore_durably_stored)
                        .await
                        .expect_err("metadata holding a key twice is refused");
                    assert!(
                        refused.is_invalid_arguments(),
                        "tag {tag}, ignoring stored {ignore_durably_stored}: {refused:?}"
                    );
                }
            }
        })
        .await;
}

/// A read of a revision's state data that is cancelled, or finds the remote disconnected, not
/// connected or in maintenance, fails with that variant.
#[test]
fn a_state_data_read_failure_keeps_cancel_and_remote_availability() {
    for read in [
        ImmutableError::from(Cancelled),
        ImmutableError::from(Disconnected),
        ImmutableError::from(NotConnected {
            reason: String::from("offline"),
        }),
        ImmutableError::from(Maintenance),
    ] {
        let code = read.ffi_code();
        let failure = state_data_read_failure(read);
        assert_eq!(failure.ffi_code(), code, "{failure:?}");
    }
}

/// Content under a revision's address that was read and can't be used as its state is told from a
/// read that failed.
#[test]
fn a_state_data_read_failure_tells_damaged_content_from_a_failed_read() {
    for (read, damaged) in [
        (ImmutableError::internal("a read that failed"), false),
        (Damaged::internal("a header with the wrong magic"), true),
        (
            ImmutableError::from(Oversized {
                context: String::new(),
            }),
            true,
        ),
        (
            ImmutableError::from(NotSupported {
                operation: String::new(),
            }),
            true,
        ),
    ] {
        let failure = state_data_read_failure(read);
        assert!(failure.is_internal(), "{failure:?}");
        assert_eq!(is_damaged(&failure), damaged, "{failure:?}");
    }
}

/// A name table the store lacks, holds damaged, fails to read or is too overloaded to read fails
/// its load as such, so that what needs the names can tell which.
///
/// The clock is paused, so a throttled read's back-off passes at once.
#[tokio::test(start_paused = true)]
async fn a_name_table_load_keeps_what_its_read_answered() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let context = |immutable| {
            Arc::new(RepositoryContext::new_server_context(
                immutable,
                mutable.clone(),
                RepositoryId::default(),
                allow_all_repositories(),
            ))
        };
        let empty_table = lore_revision::immutable::write(
            context(immutable.clone()),
            Context::default(),
            bytes::Bytes::from(vec![0; 104]),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("writing the name table");
        for fault in [
            ReadFault::Absent,
            ReadFault::Failed,
            ReadFault::Throttled,
            ReadFault::Damaged,
        ] {
            let faulty = fault
                .apply(immutable.clone(), RepositoryId::default(), empty_table)
                .await;
            let Err(failure) = NameTable::deserialize(context(faulty), empty_table.hash).await
            else {
                panic!("{fault:?}: the table loaded");
            };
            let told = match fault {
                ReadFault::Absent => is_absent(&failure),
                ReadFault::Throttled => failure.is_slow_down(),
                ReadFault::Damaged => is_damaged(&failure),
                ReadFault::Failed => failure.is_internal() && !is_damaged(&failure),
            };
            assert!(told, "{fault:?}: {failure:?}");
        }
    }))
    .await;
}
