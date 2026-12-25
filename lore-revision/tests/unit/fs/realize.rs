// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::Ordering;

use lore_base::types::FragmentFlags;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterMode;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::InstanceReadOperation;
use lore_revision::fs::filesystem_provider::test_util::PathCall;
use lore_revision::fs::filesystem_provider::test_util::PathHook;
use lore_revision::fs::filesystem_provider::test_util::TestIdentity;
use lore_revision::fs::realize::*;
use lore_revision::lore::RepositoryId;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
#[cfg(target_family = "unix")]
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::sync::SyncError;
use lore_revision::revision::sync::SyncOptions;
use lore_revision::revision::sync::SyncRealizeStats;
use lore_revision::revision::sync::SyncVerifyArgs;
use lore_revision::state;
use lore_revision::state::Mark;
use lore_revision::state::NodeMapping;
use lore_revision::state::State;
#[cfg(target_family = "unix")]
use lore_revision::util;
use lore_revision::util::path::RelativePath;
use lore_revision::util::path::RelativePathBuf;
use lore_storage::hash;
use zerocopy::FromZeros;

use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::test_repository_over;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_memory;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::repository::test_helpers::file_node;
use crate::repository::test_helpers::store_fragment;
use crate::repository::test_helpers::stored_as_list;
use crate::repository::test_helpers::working_tree_repository;
use crate::repository::test_helpers::working_tree_repository_filtered;
use crate::repository::test_helpers::working_tree_repository_over;

async fn with_execution<F: Future>(body: F) -> F::Output {
    let execution = Arc::new(lore_revision::interface::ExecutionContext::new_client(
        lore_revision::interface::LoreGlobalArgs::default(),
        lore_revision::relay::EventDispatcher::no_dispatch(),
    ));
    lore_base::runtime::LORE_CONTEXT
        .scope(execution, body)
        .await
}

fn pseudo_random_bytes(length: usize, salt: usize) -> Vec<u8> {
    (0..length)
        .map(|index| (index.wrapping_add(salt).wrapping_mul(2_654_435_761) >> 11) as u8)
        .collect()
}

/// One side of a change: the state holding a node at a path, and what it addresses.
struct Staged {
    state: Arc<State>,
    node: NodeID,
    address: lore_base::types::Address,
    mode: u16,
}

/// A state holding `node` at `path`, below the directories `path` names, under a revision of its
/// own.
async fn state_holding(
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
    node: Node,
    revision: u8,
) -> Staged {
    let state = State::new();
    state.set_revision(lore_base::types::Hash::from([revision; 32]));
    let mut directory = RelativePathBuf::new();
    for name in path
        .parent()
        .into_iter()
        .flat_map(|parent| parent.split('/'))
    {
        directory.push(name);
        lore_revision::stage::stage_single_node(
            repository.clone(),
            state.clone(),
            directory.clone().freeze(),
            Node::new_zeroed(),
            Arc::default(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("stage the directory");
    }
    let link = lore_revision::stage::stage_single_node(
        repository.clone(),
        state.clone(),
        path.clone(),
        node,
        Arc::default(),
        None,
        FilterMode::Full,
    )
    .await
    .expect("stage the node");
    Staged {
        state,
        node: link.node,
        address: node.address,
        mode: node.mode,
    }
}

async fn write_working_file(
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
    content: &[u8],
) {
    lore_io::IoDriver::global()
        .write_file_bytes(
            path.to_absolute_path(repository.require_path().expect("working tree"))
                .expect("a path below the root"),
            bytes::Bytes::copy_from_slice(content),
            false,
        )
        .await
        .expect("write working file");
}

fn side(
    repository: &Arc<RepositoryContext>,
    staged: &Staged,
    path: RelativePath,
) -> NodeChangeState {
    NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: staged.state.clone(),
            path,
            node: staged.node,
        },
        observed: None,
        flags: NodeFlags::File,
        address: staged.address,
        mode: staged.mode,
    }
}

/// Verify one merge change, whose from side is the base revision, against the
/// working tree at `state_current`, answering the change where it is to be realized.
async fn verify(
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
    base: &Staged,
    source: &Staged,
    current: &Staged,
) -> Result<Option<NodeChange>, SyncError> {
    let (verdict, change) = Box::pin(verify_action(
        repository,
        path,
        base,
        source,
        current,
        FileAction::Keep,
    ))
    .await?;
    Ok((verdict == Verdict::Realize).then_some(change))
}

/// [`verify`] for a change of a given action, answering the verdict with the change.
async fn verify_action(
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
    base: &Staged,
    source: &Staged,
    current: &Staged,
    action: FileAction,
) -> Result<(Verdict, NodeChange), SyncError> {
    let operation = repository
        .file_system()
        .begin_operation()
        .await
        .expect("filesystem operation");
    let mut change = NodeChange {
        action,
        flags: change::Flags::None,
        from: side(repository, base, path.clone()),
        to: side(repository, source, path.clone()),
    };

    let verdict = Box::pin(verify_filesystem(
        &mut change,
        repository.clone(),
        operation.read_operation().clone(),
        NodeMapping::root(repository.clone(), current.state.clone()),
        false,
        false,
        false,
        Arc::default(),
        FilterMode::Full,
        &IncomingChanges::new(Arc::default()),
    ))
    .await?;

    Ok((verdict, change))
}

/// The changes a sync still has to realize of the one change of the file at `path` from `base` to
/// `source`, verified as a sync verifies its change set over a working tree on `current`.
#[cfg(target_family = "unix")]
async fn verify_as_a_sync(
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
    base: &Staged,
    source: &Staged,
    current: &Staged,
) -> Result<Arc<Vec<NodeChange>>, SyncError> {
    let change = NodeChange {
        action: FileAction::Keep,
        flags: change::Flags::None,
        from: side(repository, base, path.clone()),
        to: side(repository, source, path.clone()),
    };
    Box::pin(verify_set(repository, &current.state, vec![change]))
        .await
        .map(|verified| verified.changes)
}

/// Record that the working file holds the current revision's content, which is what a
/// sync or a switch leaves behind.
async fn record_time(repository: &Arc<RepositoryContext>, path: &RelativePath) {
    let operation = repository
        .file_system()
        .begin_operation()
        .await
        .expect("filesystem operation");
    let info = operation.file_info(path).await.expect("file info");
    state::file_modified_time_store(repository.clone(), path, info.mtime()).await;
}

/// Adds what `make` makes of `name` below `parent`, clean.
async fn add_clean(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent: NodeID,
    (make, name): (fn(&str) -> Node, &str),
) -> NodeID {
    state
        .node_add(repository.clone(), parent, make(name), name)
        .await
        .expect("the node adds")
}

/// A directory named `name` that a commit gave an address.
fn committed_directory(name: &str) -> Node {
    Node {
        address: file(name).address,
        ..directory(name)
    }
}

/// A state holding `dir/keep.txt`, `dir/a.txt` and `other/`, clean, and `dir`'s id, `dir` as
/// `make` makes it.
async fn dir_and_other_as(
    repository: &Arc<RepositoryContext>,
    make: fn(&str) -> Node,
) -> (Arc<State>, NodeID) {
    let state = State::new();
    let dir = add_clean(repository, &state, ROOT_NODE, (make, "dir")).await;
    add_clean(repository, &state, dir, (file, "keep.txt")).await;
    add_clean(repository, &state, dir, (file, "a.txt")).await;
    add_clean(repository, &state, ROOT_NODE, (directory, "other")).await;
    (state, dir)
}

/// [`dir_and_other_as`] with `dir` committed.
async fn dir_and_other(repository: &Arc<RepositoryContext>) -> (Arc<State>, NodeID) {
    dir_and_other_as(repository, committed_directory).await
}

/// The realized move of `dir/a.txt` to `other/a.txt` in `state`.
async fn realize_move_of_a(repository: &Arc<RepositoryContext>, state: &Arc<State>) {
    let relative = |path: &str| RelativePath::new_from_initial_path(path).expect("the path");
    let from = state
        .find_node_link(repository.clone(), "dir/a.txt")
        .await
        .expect("dir/a.txt")
        .node;
    relink_moved_node(
        state,
        repository,
        &relative("dir/a.txt"),
        from,
        &relative("other/a.txt"),
        false,
    )
    .await
    .expect("the realized move");
}

/// A realized move of a file out of a directory stages the directory it left: its children
/// changed, so the commit rehashes it, which it skips for a directory not staged.
#[tokio::test]
async fn a_realized_move_out_of_a_directory_stages_the_one_it_left() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let (state, from) = dir_and_other(&repository).await;

        realize_move_of_a(&repository, &state).await;

        let left = state.node(repository.clone(), from).await.expect("dir");
        assert!(left.is_staged(), "flags {:#x}", left.flags);
    }))
    .await;
}

/// A realized move of a file out of a directory no commit gave an address, or out of one marked
/// dirty for a change of its own, leaves it unstaged, as a staged move by another route does: the
/// commit drops the one, and stages the other for its rehash once its change is left out.
#[tokio::test]
async fn a_realized_move_leaves_unstaged_a_directory_no_staged_move_stages() {
    for own_change in [false, true] {
        Box::pin(with_execution(async move {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let make = if own_change {
                committed_directory
            } else {
                directory
            };
            let (state, from) = dir_and_other_as(&repository, make).await;
            if own_change {
                let moved = Mark::dirty(
                    NodeFlags::DirtyMove,
                    state::Ext::Set(lore_revision::node::NodeExtFlags::NoFlags),
                    true,
                );
                state
                    .node_mark(&repository, from, moved)
                    .await
                    .expect("dir marked dirty as moved");
            }

            realize_move_of_a(&repository, &state).await;

            let left = state.node(repository.clone(), from).await.expect("dir");
            assert!(
                !left.is_staged(),
                "own change {own_change}: flags {:#x}",
                left.flags
            );
        }))
        .await;
    }
}

/// A realized move of a file out of a directory staged as moved keeps that directory's move: the
/// mark of the directory it left sets the base bit alone, where it is not set.
#[tokio::test]
async fn a_realized_move_out_of_a_moved_directory_keeps_its_move() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let (state, from) = dir_and_other(&repository).await;
        state
            .node_mark(&repository, from, Mark::staged(NodeFlags::StagedMove, true))
            .await
            .expect("dir staged as moved");

        realize_move_of_a(&repository, &state).await;

        let left = state.node(repository.clone(), from).await.expect("dir");
        assert!(left.is_staged_move(), "flags {:#x}", left.flags);
    }))
    .await;
}

/// A file the branch never touched, holding what the current revision says it should.
/// The merge has to be free to overwrite it.
#[tokio::test]
async fn a_clean_file_is_overwritten() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("clean.bin");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &base_content).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a clean file is not a failure")
                .is_some(),
            "The change has to reach realize"
        );
    }))
    .await;
}

/// A file reset to an earlier revision holds neither the current revision's content nor
/// the incoming content, and is still content the change accounts for.
#[tokio::test]
async fn a_file_holding_the_replaced_content_is_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("reset.bin");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        let current_content = pseudo_random_bytes(20 * 1024, 2);
        write_working_file(&repository, &path, &base_content).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&current_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("content the change replaces is not a failure")
                .is_some(),
            "The file holds what the change replaces, so the change reaches realize"
        );
    }))
    .await;
}

/// A file that holds neither the current revision's content nor the incoming content
/// is local work, and the merge has to refuse it.
#[tokio::test]
async fn a_locally_edited_file_is_refused() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("edited.bin");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &pseudo_random_bytes(20 * 1024, 2)).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .is_err(),
            "Local work must not be overwritten"
        );
    }))
    .await;
}

/// A file already holding the incoming content has nothing to realize.
#[tokio::test]
async fn a_file_already_holding_the_incoming_content_is_dropped() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("incoming.bin");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &source_content).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a file at the incoming content is not a failure")
                .is_none()
        );
    }))
    .await;
}

/// A change the target branch made, which the working tree already holds. Realizing it
/// would rewrite the file with the bytes already in it.
#[tokio::test]
async fn a_target_side_change_the_tree_already_holds_is_dropped() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("target-side.bin");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let target_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &target_content).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let current = state_holding(&repository, &path, file_node(&target_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &current, &current))
                .await
                .expect("a file at the target content is not a failure")
                .is_none()
        );
    }))
    .await;
}

/// The executable bit the working tree holds at `path`.
#[cfg(target_family = "unix")]
async fn working_executable(repository: &Arc<RepositoryContext>, path: &RelativePath) -> bool {
    let absolute = path
        .to_absolute_path(repository.require_path().expect("working tree"))
        .expect("a path below the root");
    let stat = lore_io::IoDriver::global()
        .stat(absolute)
        .await
        .expect("working file stat");
    util::fs::mode_executable_observed(stat.mode) == Some(true)
}

/// Marks the working file at `path` executable behind the repository's back, which is what a
/// user running `chmod +x` leaves: a bit no revision gave the file.
#[cfg(target_family = "unix")]
async fn make_working_executable(repository: &Arc<RepositoryContext>, path: &RelativePath) {
    let absolute = path
        .to_absolute_path(repository.require_path().expect("working tree"))
        .expect("a path below the root");
    util::fs::metadata_set_executable(&absolute, None, true).await;
}

/// A node addressing `content` and carrying the executable bit.
#[cfg(target_family = "unix")]
fn executable_node(content: &[u8]) -> Node {
    let mut node = file_node(content);
    node.mode = NodeFileMode::Executable.bits();
    node
}

/// A change that moves the executable bit alone has the bit carried by the verify that drops it,
/// once the change set has passed: the content is in place, so writing the file would replace it
/// with the bytes it already holds. The verify of the one change answers the bit as still to carry.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_mode_change_over_the_current_content_is_carried() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("current.sh");
        let content = pseudo_random_bytes(20 * 1024, 0);
        write_working_file(&repository, &path, &content).await;

        let base = state_holding(&repository, &path, file_node(&content), 1).await;
        let source = state_holding(&repository, &path, executable_node(&content), 2).await;
        let current = state_holding(&repository, &path, file_node(&content), 3).await;

        let (verdict, _) = Box::pin(verify_action(
            &repository,
            &path,
            &base,
            &source,
            &current,
            FileAction::Keep,
        ))
        .await
        .expect("a mode change over matching content is not a failure");
        assert_eq!(verdict, Verdict::CarryMode);
        assert!(!working_executable(&repository, &path).await);
        assert!(
            Box::pin(verify_as_a_sync(
                &repository,
                &path,
                &base,
                &source,
                &current
            ))
            .await
            .expect("a mode change over matching content is not a failure")
            .is_empty()
        );
        assert!(working_executable(&repository, &path).await);
    }))
    .await;
}

/// The same where the working tree ran ahead of the current revision to the incoming
/// content, which is the other place a change is dropped for holding what it carries.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_mode_change_over_the_incoming_content_is_carried() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("incoming.sh");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &source_content).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, executable_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        let (verdict, _) = Box::pin(verify_action(
            &repository,
            &path,
            &base,
            &source,
            &current,
            FileAction::Keep,
        ))
        .await
        .expect("a mode change over the incoming content is not a failure");
        assert_eq!(verdict, Verdict::CarryMode);
        assert!(!working_executable(&repository, &path).await);
        assert!(
            Box::pin(verify_as_a_sync(
                &repository,
                &path,
                &base,
                &source,
                &current
            ))
            .await
            .expect("a mode change over the incoming content is not a failure")
            .is_empty()
        );
        assert!(working_executable(&repository, &path).await);
    }))
    .await;
}

/// A bit the user set is a modification of the file in its own right, and one the content an
/// incoming revision carries answers nothing about: the change is realized rather than
/// refused, and marked so that writing the content leaves the bit standing.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_local_mode_is_kept_over_an_incoming_content_change() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("chmodded.sh");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &base_content).await;
        make_working_executable(&repository, &path).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        let change = Box::pin(verify(&repository, &path, &base, &source, &current))
            .await
            .expect("a local mode must not hold back the content a change carries")
            .expect("the change has to reach realize");
        assert!(
            change.flags.is_local_mode(),
            "the write has to be told to keep the bit the working tree holds"
        );
        assert!(
            working_executable(&repository, &path).await,
            "the verify leaves the bit as the user set it"
        );
    }))
    .await;
}

/// A change whose content the working tree already holds has only a mode to apply, and the
/// one it names is the revision's rather than the working tree's. The bit the user set stands
/// rather than being reverted to it.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_local_mode_is_not_reverted_by_a_change_carrying_the_same_content() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("standing.sh");
        let content = pseudo_random_bytes(20 * 1024, 0);
        write_working_file(&repository, &path, &content).await;
        make_working_executable(&repository, &path).await;

        let base = state_holding(&repository, &path, file_node(&content), 1).await;
        let source = state_holding(&repository, &path, file_node(&content), 2).await;
        let current = state_holding(&repository, &path, file_node(&content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a local mode is not a failure")
                .is_none(),
            "the content is in place, so the change has nothing left to write"
        );
        assert!(
            working_executable(&repository, &path).await,
            "the bit the user set is not reverted to the one the revision holds"
        );
    }))
    .await;
}

/// The same where the working tree ran ahead to the incoming content, which is the other
/// place a change is dropped for holding what it carries.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_local_mode_is_not_reverted_over_the_incoming_content() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("ahead.sh");
        let base_content = pseudo_random_bytes(20 * 1024, 0);
        let source_content = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &source_content).await;
        make_working_executable(&repository, &path).await;

        let base = state_holding(&repository, &path, file_node(&base_content), 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, file_node(&base_content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a local mode is not a failure")
                .is_none(),
            "the incoming content is in place, so the change has nothing left to write"
        );
        assert!(
            working_executable(&repository, &path).await,
            "the bit the user set is not reverted to the one the revision holds"
        );
    }))
    .await;
}

/// A leaf length this build never cuts a fragment list at, as a client of another version left
/// one.
const FOREIGN_LEAF_LEN: usize = 17 * 1024;

/// The reported shape: the current revision addresses the file as a fragment list some
/// other version of the client cut, and the file is untouched. The list is what answers
/// for it, and the merge has to be free to overwrite it.
#[tokio::test]
async fn a_clean_file_addressed_as_a_list_is_overwritten() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("listed.bin");
        let content = pseudo_random_bytes(150 * 1024, 0);
        let source_content = pseudo_random_bytes(150 * 1024, 1);
        write_working_file(&repository, &path, &content).await;

        let listed = stored_as_list(&repository, &content, FOREIGN_LEAF_LEN).await;
        assert_ne!(
            listed.address.hash,
            hash::hash_slice(&content),
            "The node has to address a list for this to be the case under test"
        );

        let base = state_holding(&repository, &path, listed, 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, listed, 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a clean file is not a failure")
                .is_some(),
            "The stored list answers for the file, so the change reaches realize"
        );
    }))
    .await;
}

/// A change that starts at the current revision measures against the node the from side
/// names, reached by id rather than by path.
#[tokio::test]
async fn a_change_starting_at_the_current_revision_is_measured_by_its_own_node() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("from-current.bin");
        let content = pseudo_random_bytes(20 * 1024, 0);
        let incoming = pseudo_random_bytes(20 * 1024, 1);
        write_working_file(&repository, &path, &content).await;

        let current = state_holding(&repository, &path, file_node(&content), 1).await;
        let source = state_holding(&repository, &path, file_node(&incoming), 2).await;

        assert!(
            Box::pin(verify(&repository, &path, &current, &source, &current))
                .await
                .expect("a clean file is not a failure")
                .is_some()
        );
    }))
    .await;
}

/// A path the current revision holds no node at is measured against the from side. That
/// node is not the current revision's, so the file is realized rather than dropped and
/// nothing is recorded against a revision that never held it.
#[tokio::test]
async fn a_path_the_current_revision_does_not_hold_is_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("untracked.bin");
        let elsewhere = RelativePathBuf::new().push_and_freeze("elsewhere.bin");
        let content = pseudo_random_bytes(20 * 1024, 0);
        write_working_file(&repository, &path, &content).await;

        let base = state_holding(&repository, &path, file_node(&content), 1).await;
        let source = state_holding(&repository, &path, file_node(&content), 2).await;
        let current = state_holding(&repository, &elsewhere, file_node(&content), 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("a readable file is not a failure")
                .is_some(),
            "The from side is not the current revision's node, so nothing may be dropped"
        );
    }))
    .await;
}

/// A rename carries a source to remove and a destination to create, which equal content
/// says nothing about, so it is realized however the addresses compare.
#[tokio::test]
async fn a_move_of_unchanged_content_is_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("moved.bin");
        let content = pseudo_random_bytes(20 * 1024, 0);
        write_working_file(&repository, &path, &content).await;

        let node = file_node(&content);
        let base = state_holding(&repository, &path, node, 1).await;
        let source = state_holding(&repository, &path, node, 2).await;
        let current = state_holding(&repository, &path, node, 3).await;

        assert_eq!(
            Box::pin(verify_action(
                &repository,
                &path,
                &base,
                &source,
                &current,
                FileAction::Move
            ))
            .await
            .expect("a clean file is not a failure")
            .0,
            Verdict::Realize,
            "A move must reach realize even where the content is already in place"
        );
    }))
    .await;
}

/// How a verified change relocates a file: its action and the paths it carries the file from and
/// to, and what the verify is asked to do with local work.
struct Relocation {
    action: FileAction,
    from: &'static str,
    to: &'static str,
    /// Keep local work rather than refuse it.
    forward_changes: bool,
    /// The caller realizes every change, whatever the verify answers, as a merge does.
    realizes_every_change: bool,
    /// The change starts at a base revision, as a three-way merge's does, and the current
    /// revision holds the file at the destination alone, as the current branch's own move leaves
    /// it.
    current_at_destination: bool,
}

/// A move of `from.bin` to `to.bin`.
const MOVE: Relocation = Relocation {
    action: FileAction::Move,
    from: "from.bin",
    to: "to.bin",
    forward_changes: false,
    realizes_every_change: false,
    current_at_destination: false,
};

/// What the verify answers for `relocation`, starting at the current revision, which holds
/// `realized` at the source, and bringing in `incoming`, where the working tree holds `working`
/// at the source, or nothing there for `None`. A relocation from a base revision starts there
/// instead, with the current revision and the working tree holding `incoming` at the destination.
async fn verify_relocation(
    relocation: Relocation,
    working: Option<&[u8]>,
    realized: &[u8],
    incoming: &[u8],
) -> Result<Verdict, SyncError> {
    let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
    let repository = working_tree_repository(dir.path()).await;
    let (from, to) = (relative(relocation.from), relative(relocation.to));
    if let Some(working) = working {
        if let Some(parent) = from.parent() {
            std::fs::create_dir_all(dir.path().join(parent)).expect("the source's directory");
        }
        write_working_file(&repository, &from, working).await;
    }
    let start = state_holding(&repository, &from, file_node(realized), 1).await;
    let target = state_holding(&repository, &to, file_node(incoming), 2).await;
    let current = if relocation.current_at_destination {
        write_working_file(&repository, &to, incoming).await;
        &state_holding(&repository, &to, file_node(incoming), 3).await
    } else {
        &start
    };
    let operation = repository
        .file_system()
        .begin_operation()
        .await
        .expect("filesystem operation");
    let mut change = NodeChange {
        action: relocation.action,
        flags: change::Flags::None,
        from: side(&repository, &start, from),
        to: side(&repository, &target, to),
    };
    Box::pin(verify_filesystem(
        &mut change,
        repository.clone(),
        operation.read_operation().clone(),
        NodeMapping::root(repository.clone(), current.state.clone()),
        relocation.forward_changes,
        relocation.realizes_every_change,
        false,
        Arc::default(),
        FilterMode::Full,
        &IncomingChanges::new(Arc::default()),
    ))
    .await
}

/// An edit at the path a move carries a file from is local work, whether or not the move
/// changes the content, and the move is refused.
#[tokio::test]
async fn a_move_of_a_locally_edited_file_is_refused() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let edited = pseudo_random_bytes(20 * 1024, 1);
        for incoming in [realized.clone(), pseudo_random_bytes(20 * 1024, 2)] {
            let verified = verify_relocation(MOVE, Some(&edited), &realized, &incoming).await;
            assert!(
                is_local_modifications(&verified),
                "an edit the move carries away must refuse it, got {verified:?}"
            );
        }
    }))
    .await;
}

/// A source holding what it was realized from, the content the move brings in, or nothing at
/// all holds no local work, and the move is realized.
#[tokio::test]
async fn a_move_of_a_file_holding_no_local_work_is_realized() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let incoming = pseudo_random_bytes(20 * 1024, 1);
        for working in [Some(&realized[..]), Some(&incoming[..]), None] {
            assert_eq!(
                verify_relocation(MOVE, working, &realized, &incoming)
                    .await
                    .expect("a source holding no local work is not a failure"),
                Verdict::Realize,
                "the move must reach realize"
            );
        }
    }))
    .await;
}

/// Keeping local changes keeps an edit a move would carry away, and leaves the move unrealized.
#[tokio::test]
async fn a_move_of_a_locally_edited_file_is_dropped_when_keeping_local_changes() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let edited = pseudo_random_bytes(20 * 1024, 1);
        let incoming = pseudo_random_bytes(20 * 1024, 2);
        let keeping = Relocation {
            forward_changes: true,
            ..MOVE
        };
        assert_eq!(
            verify_relocation(keeping, Some(&edited), &realized, &incoming)
                .await
                .expect("an edit kept is not a failure"),
            Verdict::Drop,
            "the move must not reach realize"
        );
    }))
    .await;
}

/// A caller that realizes every change it verifies cannot keep an edit a move would carry away,
/// so the move is refused even where keeping local changes is asked for.
#[tokio::test]
async fn a_move_of_a_locally_edited_file_is_refused_where_every_change_is_realized() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let edited = pseudo_random_bytes(20 * 1024, 1);
        let incoming = pseudo_random_bytes(20 * 1024, 2);
        let realizing = Relocation {
            forward_changes: true,
            realizes_every_change: true,
            ..MOVE
        };
        let verified = verify_relocation(realizing, Some(&edited), &realized, &incoming).await;
        assert!(
            is_local_modifications(&verified),
            "an edit the move carries away must refuse it, got {verified:?}"
        );
    }))
    .await;
}

/// A caller that realizes every change it verifies cannot keep an edit of a file the change
/// rewrites or deletes, so the change is refused even where keeping local changes is asked for.
#[tokio::test]
async fn an_edit_of_a_changed_file_is_refused_where_every_change_is_realized() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let edited = pseudo_random_bytes(20 * 1024, 1);
        let incoming = pseudo_random_bytes(20 * 1024, 2);
        for action in [FileAction::Keep, FileAction::Delete] {
            let change = Relocation {
                action,
                to: MOVE.from,
                forward_changes: true,
                realizes_every_change: true,
                ..MOVE
            };
            let verified = verify_relocation(change, Some(&edited), &realized, &incoming).await;
            assert!(
                is_local_modifications(&verified),
                "an edit the {action:?} changes must refuse it, got {verified:?}"
            );
        }
    }))
    .await;
}

/// A file below a directory a move renamed is carried from the path it stood at, so an edit
/// there is local work the change is refused for.
#[tokio::test]
async fn a_change_below_a_renamed_directory_to_a_locally_edited_file_is_refused() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let edited = pseudo_random_bytes(20 * 1024, 1);
        let incoming = pseudo_random_bytes(20 * 1024, 2);
        let below_renamed = Relocation {
            action: FileAction::Keep,
            from: "dir/a.bin",
            to: "newdir/a.bin",
            ..MOVE
        };
        let verified = verify_relocation(below_renamed, Some(&edited), &realized, &incoming).await;
        assert!(
            is_local_modifications(&verified),
            "an edit below the renamed directory must refuse the change, got {verified:?}"
        );
    }))
    .await;
}

/// A file at the source of the current branch's own move, which a three-way merge verifies, is
/// none the current revision holds there, so the move carries nothing away from it and is
/// realized.
#[tokio::test]
async fn an_untracked_file_at_the_source_of_the_current_branch_s_move_holds_no_local_work() {
    Box::pin(with_execution(async {
        let realized = pseudo_random_bytes(20 * 1024, 0);
        let untracked = pseudo_random_bytes(20 * 1024, 1);
        let incoming = pseudo_random_bytes(20 * 1024, 2);
        let own_move = Relocation {
            current_at_destination: true,
            ..MOVE
        };
        let verified = verify_relocation(own_move, Some(&untracked), &realized, &incoming).await;
        assert!(
            matches!(verified, Ok(Verdict::Realize)),
            "an untracked file at the source must not refuse the move, got {verified:?}"
        );
    }))
    .await;
}

/// The directory the directory tests delete, and the file below it they track.
const PLUGIN: &str = "Plugin";
const SOURCE: &str = "Plugin/Source";
const TRACKED: &str = "Plugin/Source/Plugin.Build.cs";
/// The name [`TRACKED`] ends in.
const TRACKED_NAME: &str = "Plugin.Build.cs";
const VARIANT: &str = "Plugin/Source/Plugin.build.cs";

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).unwrap()
}

fn is_local_modifications<T>(result: &Result<T, SyncError>) -> bool {
    matches!(result, Err(SyncError::LocalModifications(_)))
}

/// A state holding `files`, below [`SOURCE`], with its directories staged before them, unfiltered as
/// a revision is.
async fn plugin_tree(repository: &Arc<RepositoryContext>, files: &[(&str, &[u8])]) -> Arc<State> {
    let state = State::new();
    state.set_revision(lore_base::types::Hash::from([1; 32]));
    let directories = [(PLUGIN, Node::new_zeroed()), (SOURCE, Node::new_zeroed())];
    let files = files
        .iter()
        .map(|(path, content)| (*path, file_node(content)));
    for (path, node) in directories.into_iter().chain(files) {
        lore_revision::stage::stage_single_node(
            repository.clone(),
            state.clone(),
            relative(path),
            node,
            Arc::default(),
            None,
            FilterMode::empty(),
        )
        .await
        .expect("stage the node");
    }
    state
}

/// Writes `files` into the working tree, creating their directories.
async fn write_working_files(repository: &Arc<RepositoryContext>, files: &[(&str, &[u8])]) {
    for (path, content) in files {
        let path = relative(path);
        let absolute = path
            .to_absolute_path(repository.require_path().unwrap())
            .expect("a path below the root");
        lore_io::IoDriver::global()
            .create_dir_all(absolute.parent().unwrap())
            .await
            .unwrap();
        write_working_file(repository, &path, content).await;
    }
}

async fn working_file(repository: &Arc<RepositoryContext>, path: &str) -> Vec<u8> {
    lore_io::IoDriver::global()
        .read_file_bytes(
            relative(path)
                .to_absolute_path(repository.require_path().unwrap())
                .expect("a path below the root"),
        )
        .await
        .unwrap()
        .to_vec()
}

async fn working_path_exists(repository: &Arc<RepositoryContext>, path: &str) -> bool {
    lore_io::IoDriver::global()
        .metadata(
            relative(path)
                .to_absolute_path(repository.require_path().unwrap())
                .expect("a path below the root"),
        )
        .await
        .is_ok()
}

/// The delete of `node`, which `state` holds at `path`.
async fn delete_of(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
    node: NodeID,
) -> NodeChange {
    let path = relative(path);
    let node_flags = state.node(repository.clone(), node).await.unwrap().flags;
    let from = NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: path.clone(),
            node,
        },
        observed: None,
        flags: NodeFlags::from_bits_retain(node_flags),
        address: Default::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Delete,
        flags: change::Flags::None,
        to: from.invalid(path),
        from,
    }
}

/// The delete of the node `state` holds at `path`.
async fn delete_change(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
) -> NodeChange {
    let node = state
        .find_node_link(repository.clone(), path)
        .await
        .unwrap()
        .node;
    delete_of(repository, state, path, node).await
}

/// Verifies `change` against the working tree standing on `state` as a sync does, `incoming`
/// holding the rest of the change set.
async fn verify_change(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    change: NodeChange,
    incoming: &[NodeChange],
) -> Result<Option<NodeChange>, SyncError> {
    Box::pin(verify_change_on(repository, state, change, incoming)).await
}

/// [`verify_change`] with the working tree standing on `current` rather than on the state the
/// change starts from.
async fn verify_change_on(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    mut change: NodeChange,
    incoming: &[NodeChange],
) -> Result<Option<NodeChange>, SyncError> {
    let operation = repository.file_system().begin_operation().await.unwrap();
    let verdict = Box::pin(verify_filesystem(
        &mut change,
        repository.clone(),
        operation.read_operation().clone(),
        NodeMapping::root(repository.clone(), current.clone()),
        false,
        false,
        false,
        Arc::default(),
        FilterMode::View,
        &IncomingChanges::new(Arc::new(incoming.to_vec())),
    ))
    .await?;
    Ok((verdict == Verdict::Realize).then_some(change))
}

async fn verify_delete(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
    incoming: &[NodeChange],
) -> Result<Option<NodeChange>, SyncError> {
    let change = delete_change(repository, state, path).await;
    Box::pin(verify_change(repository, state, change, incoming)).await
}

/// Realizes `changes`, verified first where `verify` asks for it as a sync does and a forced one
/// does not.
async fn realize_verified(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    changes: Vec<NodeChange>,
    verify: bool,
) -> Result<(), SyncError> {
    let mut realized = Vec::new();
    for change in changes {
        if !verify {
            realized.push(change);
        } else if let Some(change) = Box::pin(verify_change(repository, state, change, &[])).await?
        {
            realized.push(change);
        }
    }
    let operation = repository.file_system().begin_operation().await.unwrap();
    realize_changes(
        repository.clone(),
        operation,
        Arc::new(realized),
        &[],
        None, /* No subtrees */
        None,
        false,
        None,
        Some(&EmptiedDirectories::Excluded),
        false,
        Arc::default(),
    )
    .await
}

/// Deletes [`PLUGIN`] with [`SOURCE`] and the `files` `state` holds below it.
async fn delete_plugin(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    files: &[&str],
    verify: bool,
) -> Result<(), SyncError> {
    let mut changes = Vec::new();
    for path in [PLUGIN, SOURCE].iter().chain(files) {
        changes.push(delete_change(repository, state, path).await);
    }
    Box::pin(realize_verified(repository, state, changes, verify)).await
}

/// A mount whose realize fails, here before it writes anything, leaves the realize of the other
/// mounts of a link to run to its end: the failure is returned once every mount it started is
/// realized.
#[tokio::test]
async fn a_mount_whose_realize_fails_leaves_the_other_mounts_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        write_working_files(&repository, &[(TRACKED, &content)]).await;
        let unrealizable = NodeChange {
            flags: change::Flags::Subtree,
            ..delete_change(&repository, &state, TRACKED).await
        };
        let mut deletes = Vec::new();
        for path in [PLUGIN, SOURCE, TRACKED] {
            deletes.push(delete_change(&repository, &state, path).await);
        }

        let operation = repository.file_system().begin_operation().await.unwrap();
        let applied = lore_revision::link::apply_verified_link_pins(
            &operation,
            repository.clone(),
            &[],
            vec![
                VerifiedChanges {
                    changes: Arc::new(vec![unrealizable]),
                    kept: Vec::new(),
                },
                VerifiedChanges {
                    changes: Arc::new(deletes),
                    kept: Vec::new(),
                },
            ],
        )
        .await;

        assert!(
            applied.as_ref().is_err_and(|error| error.is_internal()),
            "{applied:?}"
        );
        assert!(
            !working_path_exists(&repository, PLUGIN).await,
            "The other mount's realize ran to its end"
        );
    }))
    .await;
}

/// A working tree spelling a tracked name in another case holds the tree's own file where the
/// content agrees, which deleting its directory loses nothing of.
#[tokio::test]
async fn a_deleted_directory_holding_an_unmodified_case_variant_is_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        write_working_files(&repository, &[(VARIANT, &content)]).await;

        assert!(
            Box::pin(verify_delete(&repository, &state, PLUGIN, &[]))
                .await
                .expect("a case variant holding the tree's content is no local change")
                .is_some()
        );
    }))
    .await;
}

/// A deleted directory the current revision does not hold is measured against nothing there: the
/// file the delete's side tracks, unmodified, is no local work, and edited it is.
#[tokio::test]
async fn a_deleted_directory_the_current_revision_lacks_refuses_only_local_work() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let current = State::new();
        write_working_files(&repository, &[(TRACKED, &content)]).await;

        let delete = delete_change(&repository, &state, PLUGIN).await;
        assert!(
            Box::pin(verify_change_on(&repository, &current, delete, &[]))
                .await
                .expect("the tracked file unmodified is no local work")
                .is_some()
        );

        write_working_files(&repository, &[(TRACKED, &pseudo_random_bytes(1174, 1))]).await;
        let delete = delete_change(&repository, &state, PLUGIN).await;
        assert!(is_local_modifications(
            &Box::pin(verify_change_on(&repository, &current, delete, &[])).await
        ));
    }))
    .await;
}

/// A directory spelled in another case is local work, which the delete of its directory refuses to
/// lose, leaving the working tree as it was.
#[tokio::test]
async fn a_deleted_directory_holding_a_case_variant_directory_is_refused() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let variant = "Plugin/source/Plugin.Build.cs";
        write_working_files(&repository, &[(variant, &content)]).await;

        assert!(is_local_modifications(
            &Box::pin(delete_plugin(&repository, &state, &[TRACKED], true)).await
        ));
        assert_eq!(working_file(&repository, variant).await, content);
    }))
    .await;
}

/// A case variant holding content neither revision holds is local work.
#[tokio::test]
async fn a_deleted_directory_holding_a_modified_case_variant_is_refused() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let state = plugin_tree(&repository, &[(TRACKED, &pseudo_random_bytes(1174, 0))]).await;
        write_working_files(&repository, &[(VARIANT, &pseudo_random_bytes(1174, 1))]).await;

        assert!(is_local_modifications(
            &Box::pin(verify_delete(&repository, &state, PLUGIN, &[])).await
        ));
    }))
    .await;
}

/// A file holding the content the incoming revision moves it out of the directory with matches
/// the target, so the delete loses nothing of it.
#[tokio::test]
async fn a_deleted_directory_holding_the_content_the_target_moves_away_is_realized() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let incoming_content = pseudo_random_bytes(1174, 1);
        let state = plugin_tree(&repository, &[(TRACKED, &pseudo_random_bytes(1174, 0))]).await;
        write_working_files(&repository, &[(TRACKED, &incoming_content)]).await;

        let destination = relative("Plugin.Build.cs");
        let moved = state_holding(&repository, &destination, file_node(&incoming_content), 2).await;
        let node = state
            .find_node_link(repository.clone(), TRACKED)
            .await
            .unwrap()
            .node;
        let base = Staged {
            state: state.clone(),
            node,
            address: file_node(&pseudo_random_bytes(1174, 0)).address,
            mode: 0,
        };
        let incoming = [NodeChange {
            action: FileAction::Move,
            flags: change::Flags::Modify,
            from: side(&repository, &base, relative(TRACKED)),
            to: side(&repository, &moved, destination),
        }];

        assert!(
            Box::pin(verify_delete(&repository, &state, PLUGIN, &incoming))
                .await
                .expect("a file holding the target's content is no local change")
                .is_some()
        );
        assert!(
            is_local_modifications(
                &Box::pin(verify_delete(&repository, &state, PLUGIN, &[])).await
            ),
            "Without the move the file holds content neither revision holds"
        );
    }))
    .await;
}

/// A file the view keeps out of the change set stays when its directory is deleted, though its
/// name folds to that of a file the tree holds there, verified or forced.
#[tokio::test]
async fn a_deleted_directory_keeps_a_case_variant_of_a_file_the_view_excludes() {
    Box::pin(with_execution(async {
        for verify in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let mut filter = Filter::default();
            filter.view.add_exclusion("/Plugin/Secret.cfg").unwrap();
            let repository = working_tree_repository_filtered(dir.path(), filter).await;
            let other = "Plugin/other.txt";
            let state = plugin_tree(
                &repository,
                &[("Plugin/Secret.cfg", b"tracked secret"), (other, b"other")],
            )
            .await;
            let mine = "Plugin/secret.cfg";
            write_working_files(&repository, &[(other, b"other"), (mine, b"my own work")]).await;

            Box::pin(delete_plugin(&repository, &state, &[other], verify))
                .await
                .expect("the delete realizes");
            assert_eq!(
                working_file(&repository, mine).await,
                b"my own work",
                "The user's file stays, verified: {verify}"
            );
        }
    }))
    .await;
}

/// A directory holding the source of a move is removed once the move has carried it out,
/// verified or forced.
#[tokio::test]
async fn a_deleted_directory_a_move_empties_is_removed() {
    Box::pin(with_execution(async {
        for verify in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let content = pseudo_random_bytes(1174, 0);
            let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
            write_working_files(&repository, &[(TRACKED, &content)]).await;

            let destination = "Plugin.Build.cs";
            let moved =
                state_holding(&repository, &relative(destination), file_node(&content), 2).await;
            let source = Staged {
                state: state.clone(),
                node: state
                    .find_node_link(repository.clone(), TRACKED)
                    .await
                    .unwrap()
                    .node,
                address: moved.address,
                mode: 0,
            };
            let changes = vec![
                delete_change(&repository, &state, PLUGIN).await,
                delete_change(&repository, &state, SOURCE).await,
                NodeChange {
                    action: FileAction::Move,
                    flags: change::Flags::None,
                    from: side(&repository, &source, relative(TRACKED)),
                    to: side(&repository, &moved, relative(destination)),
                },
            ];

            Box::pin(realize_verified(&repository, &state, changes, verify))
                .await
                .expect("the move realizes");
            assert_eq!(working_file(&repository, destination).await, content);
            assert!(
                !working_path_exists(&repository, PLUGIN).await,
                "The emptied directory goes, verified: {verify}"
            );
        }
    }))
    .await;
}

/// A second spelling beside the tracked file, which stands for it, is an untracked file: holding
/// the tree's content it goes with the deleted directory, and holding other content it is kept,
/// with the directory around it, while the tracked file goes, verified or forced.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_second_spelling_beside_the_tracked_file_is_kept_as_untracked() {
    Box::pin(with_execution(async {
        let content = pseudo_random_bytes(1174, 0);
        let other = pseudo_random_bytes(1174, 1);
        for verify in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
            write_working_files(&repository, &[(TRACKED, &content), (VARIANT, &content)]).await;

            Box::pin(delete_plugin(&repository, &state, &[TRACKED], verify))
                .await
                .expect("a second spelling holding the tree's content is no local change");
            assert!(
                !working_path_exists(&repository, PLUGIN).await,
                "verified: {verify}"
            );

            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
            write_working_files(&repository, &[(TRACKED, &content), (VARIANT, &other)]).await;

            Box::pin(delete_plugin(&repository, &state, &[TRACKED], verify))
                .await
                .expect("a second spelling holding other content is an untracked file");
            assert!(
                !working_path_exists(&repository, TRACKED).await,
                "verified: {verify}: the tracked file goes"
            );
            assert_eq!(
                working_file(&repository, VARIANT).await,
                other,
                "verified: {verify}: the other spelling stays"
            );
        }
    }))
    .await;
}

/// A case-sensitive file system keeps a case variant the delete of the tracked spelling misses,
/// which the directory delete then removes, verified or forced.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_directory_takes_an_unchanged_case_variant_with_it() {
    Box::pin(with_execution(async {
        for verify in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let content = pseudo_random_bytes(1174, 0);
            let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
            write_working_files(&repository, &[(VARIANT, &content)]).await;

            Box::pin(delete_plugin(&repository, &state, &[TRACKED], verify))
                .await
                .expect("the delete realizes");
            assert!(
                !working_path_exists(&repository, PLUGIN).await,
                "The directory goes with the variant, verified: {verify}"
            );
        }
    }))
    .await;
}

/// An untracked file keeps the deleted directory, the case variant beside it going.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_directory_keeps_an_untracked_file_beside_a_case_variant() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let untracked = "Plugin/Source/notes.txt";
        write_working_files(&repository, &[(VARIANT, &content), (untracked, b"notes")]).await;

        Box::pin(delete_plugin(&repository, &state, &[TRACKED], false))
            .await
            .expect("the delete realizes");
        assert!(!working_path_exists(&repository, VARIANT).await);
        assert!(working_path_exists(&repository, untracked).await);
    }))
    .await;
}

/// Among many files the deleted directory holds, only the case variant of a file deleted directly
/// in it goes, not one folding to a file deleted in its parent.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_directory_removes_only_the_case_variants_among_its_files() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let readme = "Plugin/Readme.txt";
        let state = plugin_tree(&repository, &[(TRACKED, &content), (readme, b"readme")]).await;
        let unrelated: Vec<String> = (0..512)
            .map(|index| format!("{SOURCE}/unrelated-{index}.txt"))
            .collect();
        let parent_variant = "Plugin/Source/readme.TXT";
        let files: Vec<(&str, &[u8])> = unrelated
            .iter()
            .map(|path| (path.as_str(), b"mine".as_slice()))
            .chain([(VARIANT, content.as_slice()), (parent_variant, b"mine")])
            .collect();
        write_working_files(&repository, &files).await;

        Box::pin(delete_plugin(
            &repository,
            &state,
            &[TRACKED, readme],
            false,
        ))
        .await
        .expect("the delete realizes");
        assert!(!working_path_exists(&repository, VARIANT).await);
        assert!(working_path_exists(&repository, parent_variant).await);
        for path in &unrelated {
            assert!(working_path_exists(&repository, path).await, "{path} stays");
        }
    }))
    .await;
}

/// A directory named as a variant of a deleted file, and a file named as a variant of a deleted
/// directory, are no files the revision deletes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_directory_keeps_entries_of_another_type_under_a_case_variant_name() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let readme = "Plugin/Source/Readme.txt";
        let state = plugin_tree(&repository, &[(TRACKED, &content), (readme, b"readme")]).await;
        let directory = "Plugin/Source/readme.TXT";
        let file = "Plugin/source";
        write_working_files(&repository, &[(VARIANT, &content), (file, b"mine")]).await;
        lore_io::IoDriver::global()
            .create_dir_all(
                relative(directory)
                    .to_absolute_path(dir.path())
                    .expect("a path below the root"),
            )
            .await
            .unwrap();

        Box::pin(delete_plugin(
            &repository,
            &state,
            &[TRACKED, readme],
            false,
        ))
        .await
        .expect("the delete realizes");
        assert!(!working_path_exists(&repository, VARIANT).await);
        assert!(working_path_exists(&repository, directory).await);
        assert_eq!(working_file(&repository, file).await, b"mine");
    }))
    .await;
}

/// The delete of the link mounted at `mount`.
fn deleted_link(repository: &Arc<RepositoryContext>, mount: &str) -> NodeChange {
    let mount = relative(mount);
    let from = NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: State::new(),
            path: mount.clone(),
            node: NodeID::new_zeroed(),
        },
        observed: None,
        flags: NodeFlags::Link,
        address: Default::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Delete,
        flags: change::Flags::None,
        to: from.invalid(mount),
        from,
    }
}

/// The delete of a link takes the mount it names, not a directory spelled as a case variant of it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_link_keeps_a_directory_under_a_case_variant_of_its_mount() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let work = "libs/shared/mywork.txt";
        write_working_files(&repository, &[(work, b"untracked work")]).await;

        Box::pin(realize_verified(
            &repository,
            &State::new(),
            vec![deleted_link(&repository, "libs/Shared")],
            false,
        ))
        .await
        .expect("the delete realizes");
        assert_eq!(working_file(&repository, work).await, b"untracked work");
    }))
    .await;
}

/// A tree holding, at `mount`, a link mounting the root of a repository of its own, which holds
/// `files` by their paths below it, with the delete of that link.
async fn linked_plugin_tree(
    repository: &Arc<RepositoryContext>,
    mount: &str,
    files: &[(&str, &[u8])],
) -> (Arc<State>, NodeChange) {
    let linked_id: RepositoryId = lore_base::types::Context::from(uuid::Uuid::now_v7()).into();
    let linked = repository.to_link_context(linked_id).await;
    let linked_state = State::new();
    let mut directories: std::collections::HashMap<&str, NodeID> = Default::default();
    for (path, content) in files {
        let mut parent = ROOT_NODE;
        let mut start = 0;
        for (end, _) in path.match_indices('/') {
            let component = &path[start..end];
            parent = if let Some(&node) = directories.get(&path[..end]) {
                node
            } else {
                let node = in_memory::add(
                    &linked_state,
                    linked.clone(),
                    parent,
                    directory(component),
                    component,
                )
                .await;
                directories.insert(&path[..end], node);
                node
            };
            start = end + 1;
        }
        let name = &path[start..];
        let mut linked_file = file_node(content);
        linked_file.name_hash = hash::hash_string(name);
        in_memory::add(&linked_state, linked.clone(), parent, linked_file, name).await;
    }
    let revision = in_memory::commit(
        &linked,
        &linked_state,
        lore_base::types::Hash::default(),
        in_memory::branch_id(),
    )
    .await;

    let state = State::new();
    state.set_revision(lore_base::types::Hash::from([1; 32]));
    let (parent, name) = mount.rsplit_once('/').unwrap();
    let parent = in_memory::add(
        &state,
        repository.clone(),
        ROOT_NODE,
        directory(parent),
        parent,
    )
    .await;
    let mut link = Node::new_zeroed();
    link.flags = NodeFlags::Link.bits();
    link.mode = 0o755;
    link.name_hash = hash::hash_string(name);
    link.child = ROOT_NODE;
    link.address = lore_base::types::Address {
        hash: revision,
        context: linked_id.into(),
    };
    in_memory::add(&state, repository.clone(), parent, link, name).await;
    let delete = delete_change(repository, &state, mount).await;
    (state, delete)
}

/// The add of a file holding `incoming` at [`TRACKED`], starting at `current` with no node of its
/// own, as an add below a link that a folder replaces does.
async fn add_over_tracked(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    incoming: &[u8],
) -> NodeChange {
    let target = plugin_tree(repository, &[(TRACKED, incoming)]).await;
    let added = Staged {
        state: current.clone(),
        node: INVALID_NODE,
        address: lore_base::types::Address::default(),
        mode: 0,
    };
    let incoming_node = file_node(incoming);
    let source = Staged {
        node: target
            .find_node_link(repository.clone(), TRACKED)
            .await
            .unwrap()
            .node,
        state: target,
        address: incoming_node.address,
        mode: incoming_node.mode,
    };
    NodeChange {
        action: FileAction::Add,
        flags: change::Flags::None,
        from: side(repository, &added, relative(TRACKED)),
        to: side(repository, &source, relative(TRACKED)),
    }
}

/// Verifies `changes` against the working tree standing on `state` as a sync does.
async fn verify_set(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    changes: Vec<NodeChange>,
) -> Result<VerifiedChanges, SyncError> {
    Box::pin(verify_set_forwarding(repository, state, changes, false)).await
}

/// [`verify_set`], forwarding local changes past the sync where `forward_changes` says so.
async fn verify_set_forwarding(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    changes: Vec<NodeChange>,
    forward_changes: bool,
) -> Result<VerifiedChanges, SyncError> {
    let operation = repository.file_system().begin_operation().await.unwrap();
    Box::pin(verify_filesystem_for_changes(Arc::new(SyncVerifyArgs {
        changes: Arc::new(changes),
        repository_current: repository.clone(),
        operation,
        current: NodeMapping::root(repository.clone(), state.clone()),
        options: Arc::new(SyncOptions {
            forward_changes,
            ..Default::default()
        }),
        carries_modes: true,
    })))
    .await
}

/// An add below a deleted link whose file already holds the incoming content is left to the
/// delete to keep, however the delete spells the mount, as the delete matches it ignoring case.
#[tokio::test]
async fn an_add_below_a_deleted_link_over_the_incoming_content_is_kept() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let linked = pseudo_random_bytes(20 * 1024, 0);
        let incoming = pseudo_random_bytes(20 * 1024, 1);
        write_working_files(&repository, &[(TRACKED, &incoming)]).await;
        let current = plugin_tree(&repository, &[(TRACKED, &linked)]).await;
        let add = add_over_tracked(&repository, &current, &incoming).await;

        for mount in [SOURCE.to_string(), SOURCE.to_lowercase()] {
            let VerifiedChanges { changes, kept } = verify_set(
                &repository,
                &current,
                vec![deleted_link(&repository, &mount), add.clone()],
            )
            .await
            .expect("a file holding the incoming content is not a local change");
            assert_eq!(
                changes
                    .iter()
                    .map(|change| change.path().as_str())
                    .collect::<Vec<_>>(),
                [mount.as_str()],
                "The file holds what the add writes"
            );
            assert_eq!(
                kept,
                [relative(TRACKED)],
                "The delete of the link at {mount} keeps the file"
            );
        }
    }))
    .await;
}

/// An add below a deleted link is measured against the file the current revision holds through
/// the link's mount, however the delete spells the mount, so a file holding that content is
/// realized rather than refused.
#[tokio::test]
async fn an_add_below_a_deleted_link_is_measured_against_the_linked_file() {
    Box::pin(with_execution(async {
        for mount in [SOURCE.to_string(), SOURCE.to_lowercase()] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let linked = pseudo_random_bytes(20 * 1024, 0);
            let incoming = pseudo_random_bytes(20 * 1024, 1);
            write_working_files(&repository, &[(TRACKED, &linked)]).await;
            let (current, delete) =
                linked_plugin_tree(&repository, &mount, &[(TRACKED_NAME, &linked)]).await;
            let add = add_over_tracked(&repository, &current, &incoming).await;

            assert!(
                Box::pin(verify_change(&repository, &current, add, &[delete]))
                    .await
                    .expect("a file holding the linked content is not a local change")
                    .is_some(),
                "The file holds what the link at {mount} held, so the add is realized over it"
            );
        }
    }))
    .await;
}

/// A file the view kept out of a link's mount is the user's own, whatever it holds, so an add
/// below the deleted link that would overwrite it is refused.
#[tokio::test]
async fn an_add_below_a_deleted_link_refuses_a_file_the_view_excluded() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let mut filter = Filter::default();
        filter.view.add_exclusion(&format!("/{TRACKED}")).unwrap();
        let repository = working_tree_repository_filtered(dir.path(), filter).await;
        let linked = pseudo_random_bytes(20 * 1024, 0);
        let incoming = pseudo_random_bytes(20 * 1024, 1);
        write_working_files(&repository, &[(TRACKED, &linked)]).await;
        let (current, delete) =
            linked_plugin_tree(&repository, SOURCE, &[(TRACKED_NAME, &linked)]).await;
        let add = add_over_tracked(&repository, &current, &incoming).await;

        let result = Box::pin(verify_change(&repository, &current, add, &[delete])).await;
        assert!(
            is_local_modifications(&result),
            "The add would overwrite the user's file: {result:?}"
        );
        assert_eq!(working_file(&repository, TRACKED).await, linked);
    }))
    .await;
}

/// The check of a directory deleted as a whole looks through the mount of a link below it: a file
/// the link tracks that holds what the link holds passes, and one holding other content refuses
/// the sync.
#[tokio::test]
async fn a_deleted_directory_refuses_a_modified_file_in_the_mount_of_a_link_below_it() {
    Box::pin(with_execution(async {
        let linked = pseudo_random_bytes(20 * 1024, 0);
        let modified = pseudo_random_bytes(20 * 1024, 1);
        for (content, refused) in [(&linked, false), (&modified, true)] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            write_working_files(&repository, &[(TRACKED, content)]).await;
            let (current, _) =
                linked_plugin_tree(&repository, SOURCE, &[(TRACKED_NAME, &linked)]).await;
            let parent = SOURCE.rsplit_once('/').unwrap().0;
            let mut whole = delete_change(&repository, &current, parent).await;
            whole.flags = change::Flags::Subtree;

            let result = verify_set(&repository, &current, vec![whole]).await;
            if refused {
                assert!(
                    result
                        .as_ref()
                        .is_err_and(SyncError::is_local_modifications),
                    "A modified file the link tracks refuses the sync: {:?}",
                    result.map(|verified| verified.changes)
                );
            } else {
                assert!(
                    result.is_ok(),
                    "A file holding what the link holds is no local work: {:?}",
                    result.map(|verified| verified.changes)
                );
            }
            assert_eq!(working_file(&repository, TRACKED).await, content.as_slice());
        }
    }))
    .await;
}

/// The delete of a link keeps a file below its mount that already holds what replaces it, without
/// writing it again, and removes what the link alone held there.
#[tokio::test]
async fn a_deleted_link_keeps_a_file_already_holding_what_replaces_it() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(20 * 1024, 0);
        let linked_only = "Plugin/Source/linked.txt";
        write_working_files(
            &repository,
            &[(TRACKED, &content), (linked_only, b"linked")],
        )
        .await;
        let (current, delete) = linked_plugin_tree(
            &repository,
            SOURCE,
            &[(TRACKED_NAME, &content), ("linked.txt", b"linked")],
        )
        .await;
        let add = add_over_tracked(&repository, &current, &content).await;
        let VerifiedChanges { changes, kept } =
            verify_set(&repository, &current, vec![delete, add])
                .await
                .expect("a file holding the incoming content is not a local change");
        assert_eq!(
            changes
                .iter()
                .map(|change| change.path().as_str())
                .collect::<Vec<_>>(),
            [SOURCE],
            "Only the link delete is left to realize"
        );
        assert_eq!(kept, [relative(TRACKED)]);

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            changes,
            &kept,
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the link delete realizes");
        assert_eq!(working_file(&repository, TRACKED).await, content);
        assert!(
            !working_path_exists(&repository, linked_only).await,
            "What the link alone held goes with it"
        );
    }))
    .await;
}

/// The delete of a link removes every file the link tracks in a wide mount but the files it keeps,
/// and every directory but those holding them.
#[tokio::test]
async fn a_deleted_link_removes_a_wide_mount_around_the_files_it_keeps() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let nested = "Plugin/Source/Nested/kept.txt";
        let siblings: Vec<String> = (0..1500)
            .map(|index| format!("Plugin/Source/sibling-{index}.txt"))
            .collect();
        let mut files: Vec<(&str, &[u8])> = siblings
            .iter()
            .map(|path| (path.as_str(), b"linked".as_slice()))
            .collect();
        files.extend([
            (TRACKED, b"kept".as_slice()),
            (nested, b"kept".as_slice()),
            ("Plugin/Source/Nested/linked.txt", b"linked".as_slice()),
            ("Plugin/Source/Gone/linked.txt", b"linked".as_slice()),
        ]);
        write_working_files(&repository, &files).await;
        let (_current, delete) =
            linked_plugin_tree(&repository, SOURCE, &below_mount(&files)).await;

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![delete]),
            &[relative(TRACKED), relative(nested)],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the link delete realizes");

        let mut left: Vec<String> = files_below(dir.path().join(SOURCE));
        left.sort();
        assert_eq!(left, ["Nested/kept.txt", TRACKED_NAME]);
    }))
    .await;
}

/// The delete of a link removes the files the link tracks beside a kept file at every level of a
/// deep path to it.
#[tokio::test]
async fn a_deleted_link_removes_a_deep_mount_around_the_file_it_keeps() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let levels: Vec<String> = (0..30)
            .scan(String::from(SOURCE), |path, level| {
                path.push_str(&format!("/d{level}"));
                Some(path.clone())
            })
            .collect();
        let kept = format!("{}/kept.txt", levels.last().unwrap());
        let siblings: Vec<String> = levels
            .iter()
            .map(|level| format!("{level}/sibling.txt"))
            .collect();
        let mut files: Vec<(&str, &[u8])> = siblings
            .iter()
            .map(|path| (path.as_str(), b"linked".as_slice()))
            .collect();
        files.push((kept.as_str(), b"kept".as_slice()));
        write_working_files(&repository, &files).await;
        let (_current, delete) =
            linked_plugin_tree(&repository, SOURCE, &below_mount(&files)).await;

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![delete]),
            &[relative(&kept)],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the link delete realizes");

        assert_eq!(
            files_below(dir.path().join(SOURCE)),
            [kept.strip_prefix(&format!("{SOURCE}/")).unwrap()]
        );
    }))
    .await;
}

/// `files`, below [`SOURCE`], by their paths below it, as the link mounted there tracks them.
fn below_mount<'a>(files: &[(&'a str, &'a [u8])]) -> Vec<(&'a str, &'a [u8])> {
    files
        .iter()
        .map(|(path, content)| (&path[SOURCE.len() + 1..], *content))
        .collect()
}

/// The delete of a link keeps an entry spelled in another case beside the spelling the link
/// tracks, which the link does not track, with what it holds.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_link_keeps_another_spelling_beside_a_tracked_entry() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let tracked: [(&str, &[u8]); 2] = [
            ("Plugin/Source/Docs/a.txt", b"linked"),
            ("Plugin/Source/Readme.txt", b"linked"),
        ];
        let mine: [(&str, &[u8]); 2] = [
            ("Plugin/Source/docs/a.txt", b"mine"),
            ("Plugin/Source/readme.txt", b"mine"),
        ];
        write_working_files(&repository, &tracked).await;
        write_working_files(&repository, &mine).await;
        let (current, delete) =
            linked_plugin_tree(&repository, SOURCE, &below_mount(&tracked)).await;

        Box::pin(realize_verified(&repository, &current, vec![delete], false))
            .await
            .expect("the link delete realizes");

        let mut left = files_below(dir.path().join(SOURCE));
        left.sort();
        assert_eq!(left, ["docs/a.txt", "readme.txt"]);
        for (path, content) in mine {
            assert_eq!(working_file(&repository, path).await, content);
        }
    }))
    .await;
}

/// Removing a link's mount walks a directory the view excludes while a rule re-includes files
/// below it, and takes the file the link tracks there that the view keeps, as a clone wrote it.
/// It keeps a file the link doesn't track, a file the link tracks that the view excludes, a
/// directory the view excludes with everything below it, and the directories holding them. A
/// walked directory left with nothing goes with the mount.
#[tokio::test]
async fn a_removed_link_mount_walks_a_directory_the_view_reaches_into() {
    Box::pin(with_execution(async {
        for keeps_entries in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let mut filter = Filter::default();
            filter.view.add_exclusion("/*").unwrap();
            filter
                .view
                .add_inclusion(&format!("/{SOURCE}/Nested/*.txt"))
                .unwrap();
            let repository = working_tree_repository_filtered(dir.path(), filter).await;
            let tracked = ["Nested/kept.txt", "Nested/excluded.bin", "Other/other.txt"];
            let written: &[&str] = if keeps_entries {
                &[
                    "Nested/kept.txt",
                    "Nested/excluded.bin",
                    "Nested/untracked.txt",
                    "Other/other.txt",
                ]
            } else {
                &["Nested/kept.txt"]
            };
            let files: Vec<(String, &[u8])> = written
                .iter()
                .map(|path| (format!("{SOURCE}/{path}"), b"linked".as_slice()))
                .collect();
            let files: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(path, content)| (path.as_str(), *content))
                .collect();
            write_working_files(&repository, &files).await;
            let linked_id: RepositoryId =
                lore_base::types::Context::from(uuid::Uuid::now_v7()).into();
            let linked = repository.to_link_context(linked_id).await;
            let tree = State::new();
            for name in ["Nested", "Other"] {
                let parent =
                    in_memory::add(&tree, linked.clone(), ROOT_NODE, directory(name), name).await;
                for path in tracked {
                    if let Some(file) = path.strip_prefix(&format!("{name}/")) {
                        in_memory::add(&tree, linked.clone(), parent, linked_file(file), file)
                            .await;
                    }
                }
            }

            let operation = repository.file_system().begin_operation().await.unwrap();
            Box::pin(remove_link_mount(
                &operation,
                &repository.filter,
                repository.path(),
                &relative(SOURCE),
                Some((ROOT_NODE, (linked, tree))),
                &[],
            ))
            .await
            .expect("the mount is removed");

            if keeps_entries {
                let mut left = files_below(dir.path().join(SOURCE));
                left.sort();
                assert_eq!(
                    left,
                    [
                        "Nested/excluded.bin",
                        "Nested/untracked.txt",
                        "Other/other.txt"
                    ]
                );
            } else {
                assert!(!working_path_exists(&repository, SOURCE).await);
            }
        }
    }))
    .await;
}

/// A file node named `name` holding what [`a_removed_link_mount_takes_each_spelling_its_tree_tracks`]
/// and [`a_removed_link_mount_walks_a_directory_the_view_reaches_into`] write.
fn linked_file(name: &str) -> Node {
    let mut node = file_node(b"linked");
    node.name_hash = hash::hash_string(name);
    node
}

/// Removing a link's mount takes each spelling of a name the link's tree tracks twice, which a
/// tree published before such pairs were refused holds.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_removed_link_mount_takes_each_spelling_its_tree_tracks() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let tracked = ["Docs/a.txt", "docs/a.txt", "Readme.txt", "readme.txt"];
        let files: Vec<(String, &[u8])> = tracked
            .iter()
            .map(|path| (format!("{SOURCE}/{path}"), b"linked".as_slice()))
            .collect();
        let files: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(path, content)| (path.as_str(), *content))
            .collect();
        write_working_files(&repository, &files).await;
        let linked_id: RepositoryId = lore_base::types::Context::from(uuid::Uuid::now_v7()).into();
        let linked = repository.to_link_context(linked_id).await;
        let tree = State::new();
        for spelling in ["Docs", "docs"] {
            let parent = in_memory::add(
                &tree,
                linked.clone(),
                ROOT_NODE,
                directory(spelling),
                spelling,
            )
            .await;
            in_memory::add(&tree, linked.clone(), parent, linked_file("a.txt"), "a.txt").await;
        }
        for name in ["Readme.txt", "readme.txt"] {
            in_memory::add(&tree, linked.clone(), ROOT_NODE, linked_file(name), name).await;
        }

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(remove_link_mount(
            &operation,
            &repository.filter,
            repository.path(),
            &relative(SOURCE),
            Some((ROOT_NODE, (linked, tree))),
            &[],
        ))
        .await
        .expect("the mount is removed");

        assert!(!working_path_exists(&repository, SOURCE).await);
    }))
    .await;
}

/// The files below `root`, as paths relative to it.
fn files_below(root: std::path::PathBuf) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path.strip_prefix(&root).unwrap();
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files
}

/// The delete of a link keeps a local edit below its mount that a sync forwards past it.
#[tokio::test]
async fn a_deleted_link_keeps_a_forwarded_local_edit() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let linked = pseudo_random_bytes(20 * 1024, 0);
        let incoming = pseudo_random_bytes(20 * 1024, 1);
        let edited = pseudo_random_bytes(20 * 1024, 2);
        write_working_files(&repository, &[(TRACKED, &edited)]).await;
        let (current, delete) =
            linked_plugin_tree(&repository, SOURCE, &[(TRACKED_NAME, &linked)]).await;
        let add = add_over_tracked(&repository, &current, &incoming).await;

        let VerifiedChanges { changes, kept } = Box::pin(verify_set_forwarding(
            &repository,
            &current,
            vec![delete, add],
            true,
        ))
        .await
        .expect("a forwarded edit is not refused");
        assert_eq!(kept, [relative(TRACKED)]);
        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            changes,
            &kept,
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the link delete realizes");
        assert_eq!(working_file(&repository, TRACKED).await, edited);
    }))
    .await;
}

/// The add of `node` at `path`.
fn add_of(repository: &Arc<RepositoryContext>, path: &str, node: NodeID) -> NodeChange {
    let to = NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: State::new(),
            path: relative(path),
            node,
        },
        observed: None,
        flags: NodeFlags::File,
        address: Default::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Add,
        flags: change::Flags::None,
        from: to.invalid(relative(path)),
        to,
    }
}

/// The action and path of each change the dependency set `inclusion_set` keeps of `changes`.
fn kept_in_dependency_set(changes: Vec<NodeChange>, inclusion_set: &[NodeID]) -> Vec<String> {
    let included = |change: &NodeChange| {
        let node = match change.action {
            FileAction::Delete => change.from.mapping.node,
            _ => change.to.mapping.node,
        };
        inclusion_set.contains(&node)
    };
    changes_in_dependency_set(changes, included)
        .iter()
        .map(|change| format!("{} {}", change.action.as_string_short(), change.path()))
        .collect()
}

/// A dependency set holding a file below the mount of a deleted link keeps the link delete and
/// every change below the mount, in their order, however the delete spells the mount.
#[tokio::test]
async fn a_dependency_set_below_a_deleted_link_lands_what_replaces_it_whole() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        for mount in [SOURCE.to_string(), SOURCE.to_lowercase()] {
            let changes = vec![
                deleted_link(&repository, &mount),
                add_of(&repository, SOURCE, 11),
                add_of(&repository, TRACKED, 12),
                add_of(&repository, VARIANT, 13),
                add_of(&repository, "Plugin/outside.txt", 14),
            ];
            assert_eq!(
                kept_in_dependency_set(changes, &[12]),
                [
                    format!("D {mount}"),
                    format!("A {SOURCE}"),
                    format!("A {TRACKED}"),
                    format!("A {VARIANT}"),
                ],
                "The link at {mount} goes, and the folder lands whole"
            );
        }
    }))
    .await;
}

/// A dependency set holding a file below nested deleted links keeps everything below the
/// outermost mount.
#[tokio::test]
async fn a_dependency_set_below_nested_deleted_links_lands_the_outermost_whole() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let changes = vec![
            deleted_link(&repository, PLUGIN),
            deleted_link(&repository, SOURCE),
            add_of(&repository, TRACKED, 12),
            add_of(&repository, "Plugin/outside.txt", 14),
            add_of(&repository, "elsewhere.txt", 15),
        ];
        assert_eq!(
            kept_in_dependency_set(changes, &[12]),
            [
                format!("D {PLUGIN}"),
                format!("D {SOURCE}"),
                format!("A {TRACKED}"),
                "A Plugin/outside.txt".to_string(),
            ],
        );
    }))
    .await;
}

/// A dependency set holding what replaces a link at its own mount keeps the link delete.
#[tokio::test]
async fn a_dependency_set_holding_what_replaces_a_link_at_its_mount_keeps_the_link_delete() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let changes = vec![
            deleted_link(&repository, SOURCE),
            add_of(&repository, SOURCE, 11),
        ];
        assert_eq!(
            kept_in_dependency_set(changes, &[11]),
            [format!("D {SOURCE}"), format!("A {SOURCE}")],
        );
    }))
    .await;
}

/// A dependency set holding nothing below the mount of a deleted link keeps the link in place.
#[tokio::test]
async fn a_dependency_set_outside_a_deleted_link_keeps_only_what_it_holds() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let changes = vec![
            deleted_link(&repository, SOURCE),
            add_of(&repository, TRACKED, 12),
            add_of(&repository, "Plugin/outside.txt", 14),
        ];
        assert_eq!(
            kept_in_dependency_set(changes, &[14]),
            ["A Plugin/outside.txt"],
        );
    }))
    .await;
}

/// Adds a file holding `content` at [`VARIANT`] to `state`, beside the one at [`TRACKED`].
#[cfg(target_os = "linux")]
async fn track_variant(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    content: &[u8],
) -> NodeID {
    let source = state
        .find_node_link(repository.clone(), SOURCE)
        .await
        .unwrap()
        .node;
    let name = "Plugin.build.cs";
    let mut node = file_node(content);
    node.name_hash = hash::hash_string(name);
    state
        .node_add(repository.clone(), source, node, name)
        .await
        .unwrap()
}

/// A tree holding two spellings of one name tracks the one on disk, which the delete of the
/// other leaves alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_delete_leaves_a_second_tracked_spelling_alone() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let deleted = delete_change(&repository, &state, TRACKED).await;
        track_variant(&repository, &state, &content).await;
        write_working_files(&repository, &[(VARIANT, &content)]).await;

        Box::pin(realize_verified(&repository, &state, vec![deleted], true))
            .await
            .expect("the delete realizes");
        assert!(working_path_exists(&repository, VARIANT).await);
    }))
    .await;
}

/// A move whose destination the working tree holds already, an untracked file here, leaves the
/// entry the working tree holds its source in under another spelling where it stands, and writes
/// the destination over what stood there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_move_onto_an_occupied_destination_leaves_the_other_spelling_of_its_source() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        store_fragment(
            &repository,
            &content,
            FragmentFlags::empty(),
            content.len() as u64,
        )
        .await;
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let destination = "Plugin/Moved.cs";
        write_working_files(
            &repository,
            &[(VARIANT, &content), (destination, b"untracked")],
        )
        .await;
        let from = Staged {
            state: state.clone(),
            node: state
                .find_node_link(repository.clone(), TRACKED)
                .await
                .unwrap()
                .node,
            address: file_node(&content).address,
            mode: 0,
        };
        let to = state_holding(&repository, &relative(destination), file_node(&content), 2).await;
        let moved = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side(&repository, &from, relative(TRACKED)),
            to: side(&repository, &to, relative(destination)),
        };

        Box::pin(realize_verified(&repository, &state, vec![moved], false))
            .await
            .expect("the move realizes");
        assert_eq!(working_file(&repository, VARIANT).await, content);
        assert_eq!(working_file(&repository, destination).await, content);
    }))
    .await;
}

/// A merge's move starts from the base revision, while the working tree stands on the revision
/// the merge applies to. The entry the working tree holds the source in under another spelling
/// is paired with the node that revision holds, and moved where it holds that node's content,
/// edited since the base, with the merged content written over it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_merge_moves_the_other_spelling_of_a_source_edited_since_the_base() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let base_content = pseudo_random_bytes(1174, 0);
        let current_content = pseudo_random_bytes(1174, 1);
        let merged = pseudo_random_bytes(1174, 2);
        store_fragment(
            &repository,
            &merged,
            FragmentFlags::empty(),
            merged.len() as u64,
        )
        .await;
        let base = plugin_tree(&repository, &[(TRACKED, &base_content)]).await;
        let current = plugin_tree(&repository, &[(TRACKED, &current_content)]).await;
        current.set_revision(lore_base::types::Hash::from([3; 32]));
        write_working_files(&repository, &[(VARIANT, &current_content)]).await;
        let from = Staged {
            state: base.clone(),
            node: base
                .find_node_link(repository.clone(), TRACKED)
                .await
                .unwrap()
                .node,
            address: file_node(&base_content).address,
            mode: 0,
        };
        let destination = "Plugin/Moved.cs";
        let to = state_holding(&repository, &relative(destination), file_node(&merged), 2).await;
        let moved = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side(&repository, &from, relative(TRACKED)),
            to: side(&repository, &to, relative(destination)),
        };

        let operation = repository.file_system().begin_operation().await.unwrap();
        realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![moved]),
            &[],
            None, /* No subtrees */
            None,
            false,
            Some(MergeCurrent::new(current)),
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        )
        .await
        .expect("the merge realizes");
        assert!(!working_path_exists(&repository, VARIANT).await);
        assert_eq!(working_file(&repository, destination).await, merged);
    }))
    .await;
}

/// A move into a directory the sync adds carries the file there, though the realize of the
/// directory's add creates nothing ahead of the file it holds: the rename creates the directory it
/// lands in.
#[tokio::test]
async fn a_move_into_an_added_directory_creates_it() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        write_working_files(&repository, &[(TRACKED, &content)]).await;
        let from = Staged {
            node: state
                .find_node_link(repository.clone(), TRACKED)
                .await
                .unwrap()
                .node,
            state,
            address: file_node(&content).address,
            mode: 0,
        };
        let destination = "Moved/Plugin.Build.cs";
        let to = state_holding(&repository, &relative(destination), file_node(&content), 2).await;
        let mut added = add_of(
            &repository,
            "Moved",
            to.state
                .find_node_link(repository.clone(), "Moved")
                .await
                .unwrap()
                .node,
        );
        added.to.mapping.state = to.state.clone();
        added.to.flags = NodeFlags::empty();
        let moved = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side(&repository, &from, relative(TRACKED)),
            to: side(&repository, &to, relative(destination)),
        };

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![added, moved]),
            &[],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the move realizes");
        assert!(!working_path_exists(&repository, TRACKED).await);
        assert_eq!(working_file(&repository, destination).await, content);
    }))
    .await;
}

/// A move into a directory the sync adds carries the entry the working tree holds its source in
/// under another spelling there, creating the directory it lands in.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_move_into_an_added_directory_carries_the_other_spelling_of_its_source() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        write_working_files(&repository, &[(VARIANT, &content)]).await;
        let from = Staged {
            node: state
                .find_node_link(repository.clone(), TRACKED)
                .await
                .unwrap()
                .node,
            state,
            address: file_node(&content).address,
            mode: 0,
        };
        let destination = "Moved/Plugin.Build.cs";
        let to = state_holding(&repository, &relative(destination), file_node(&content), 2).await;
        let moved = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side(&repository, &from, relative(TRACKED)),
            to: side(&repository, &to, relative(destination)),
        };

        let operation = repository.file_system().begin_operation().await.unwrap();
        Box::pin(realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![moved]),
            &[],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        ))
        .await
        .expect("the move realizes");
        assert!(!working_path_exists(&repository, VARIANT).await);
        assert_eq!(working_file(&repository, destination).await, content);
    }))
    .await;
}

/// A move into a directory the realize adds whose renames are refused is realized by writing the
/// node at its destination, in the directory the write creates: the rename removes the directory it
/// created for the refused second rename, and nothing else.
#[tokio::test]
async fn a_refused_move_into_an_added_directory_writes_its_destination() {
    Box::pin(with_execution(async {
        let (immutable_store, mutable_store, _) =
            test_store_create().await.expect("Making test stores");
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        std::fs::create_dir(dir.path().join("Dir")).expect("the source on disk");
        let filesystem = Arc::new(TestFilesystemProvider::reading(dir.path()));
        let repository = test_repository_over(immutable_store, mutable_store, filesystem.clone());
        let state = State::new();
        let node = add_clean(&repository, &state, ROOT_NODE, (directory, "Dir")).await;
        let side = |path: &str| NodeChangeState {
            mapping: NodeMapping {
                repository: repository.clone(),
                state: state.clone(),
                path: relative(path),
                node,
            },
            observed: None,
            flags: NodeFlags::NoFlags,
            address: Default::default(),
            mode: 0,
        };
        let change = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side("Dir"),
            to: side("New/Dir"),
        };
        let operation = repository.file_system().begin_operation().await.unwrap();
        realize_changes(
            repository.clone(),
            operation,
            Arc::new(vec![change]),
            &[],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        )
        .await
        .expect("a refused rename is realized by writing the node");

        assert_eq!(filesystem.removed.lock().as_slice(), ["New/Dir"]);
        assert!(dir.path().join("New/Dir").is_dir());
        assert!(dir.path().join("Dir").is_dir());
    }))
    .await;
}

/// A file a move carries out of the deleted directory is judged against that move's target, not
/// against the target of a move from another spelling of its name, whichever spelling the working
/// tree holds and in either order of the moves.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_deleted_directory_judges_a_file_against_the_move_of_its_own_spelling() {
    Box::pin(with_execution(async {
        let tracked = pseudo_random_bytes(1174, 0);
        let variant = pseudo_random_bytes(1174, 1);
        let edited = pseudo_random_bytes(1174, 2);
        for edits_variant in [true, false] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let repository = working_tree_repository(dir.path()).await;
            let state = plugin_tree(&repository, &[(TRACKED, &tracked)]).await;
            let tracked_node = state
                .find_node_link(repository.clone(), TRACKED)
                .await
                .unwrap()
                .node;
            let variant_node = track_variant(&repository, &state, &variant).await;
            let tracked_move = (TRACKED, tracked_node, &tracked, "Tracked.cs");
            let variant_move = (VARIANT, variant_node, &variant, "Variant.cs");
            let (edited_path, sources) = if edits_variant {
                (VARIANT, [variant_move, tracked_move])
            } else {
                (TRACKED, [tracked_move, variant_move])
            };
            write_working_files(&repository, &[(edited_path, &edited)]).await;

            let mut moves = Vec::new();
            for (index, (source, node, content, destination)) in sources.into_iter().enumerate() {
                let from = Staged {
                    state: state.clone(),
                    node,
                    address: file_node(content).address,
                    mode: 0,
                };
                let carried = if index == 0 { content } else { &edited };
                let destination = relative(destination);
                let to = state_holding(&repository, &destination, file_node(carried), 2).await;
                moves.push(NodeChange {
                    action: FileAction::Move,
                    flags: change::Flags::None,
                    from: side(&repository, &from, relative(source)),
                    to: side(&repository, &to, destination),
                });
            }

            for _ in 0..2 {
                assert!(
                    is_local_modifications(
                        &Box::pin(verify_delete(&repository, &state, PLUGIN, &moves)).await
                    ),
                    "The edit of {edited_path} goes with the move of its own spelling, which \
                     carries other content"
                );
                moves.reverse();
            }
        }
    }))
    .await;
}

/// A forced delete keeps a file spelled as a case variant of a deleted file where it holds other
/// content of the same size, and the directory with it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_forced_delete_keeps_a_case_variant_holding_other_content() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let content = pseudo_random_bytes(1174, 0);
        let state = plugin_tree(&repository, &[(TRACKED, &content)]).await;
        let mine = pseudo_random_bytes(1174, 1);
        write_working_files(&repository, &[(TRACKED, &content), (VARIANT, &mine)]).await;

        Box::pin(delete_plugin(&repository, &state, &[TRACKED], false))
            .await
            .expect("the delete realizes");
        assert!(!working_path_exists(&repository, TRACKED).await);
        assert_eq!(working_file(&repository, VARIANT).await, mine);
    }))
    .await;
}

/// A merge verifies under the ignore file, which can let an edited case variant of a committed
/// file it ignores reach the realize. Deleting the directory keeps the edited file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_merge_deleting_a_directory_keeps_an_edited_case_variant_of_an_ignored_file() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let mut filter = Filter::default();
        filter.ignore.add_exclusion("*.cs").unwrap();
        let repository = working_tree_repository_filtered(dir.path(), filter).await;
        let state = plugin_tree(&repository, &[(TRACKED, &pseudo_random_bytes(1174, 0))]).await;
        let edited = pseudo_random_bytes(1174, 1);
        write_working_files(&repository, &[(VARIANT, &edited)]).await;

        let mut changes = Vec::new();
        let mut refused = false;
        for path in [PLUGIN, SOURCE, TRACKED] {
            let mut change = delete_change(&repository, &state, path).await;
            let operation = repository.file_system().begin_operation().await.unwrap();
            refused |= Box::pin(verify_filesystem(
                &mut change,
                repository.clone(),
                operation.read_operation().clone(),
                NodeMapping::root(repository.clone(), state.clone()),
                false,
                false,
                false,
                Arc::default(),
                FilterMode::Full,
                &IncomingChanges::new(Arc::default()),
            ))
            .await
            .is_err();
            changes.push(change);
        }
        if !refused {
            let operation = repository.file_system().begin_operation().await.unwrap();
            realize_changes(
                repository.clone(),
                operation,
                Arc::new(changes),
                &[],
                None, /* No subtrees */
                None,
                false,
                Some(MergeCurrent::new(state.clone())),
                Some(&EmptiedDirectories::Excluded),
                false,
                Arc::default(),
            )
            .await
            .expect("the merge realizes");
        }
        assert_eq!(working_file(&repository, VARIANT).await, edited);
    }))
    .await;
}

/// A file addressed as a list nothing in the store holds, so no hash check can
/// establish anything about it.
///
/// Unresolved has to read as modified, and the merge refuses. What spares an
/// untouched file that fate is the modified time recorded against the current
/// revision, which the base revision's node could never carry.
#[tokio::test]
async fn an_unresolvable_chunking_is_refused_until_a_recorded_time_answers() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = RelativePathBuf::new().push_and_freeze("unresolvable.bin");
        let base_content = pseudo_random_bytes(150 * 1024, 0);
        let source_content = pseudo_random_bytes(150 * 1024, 1);
        write_working_file(&repository, &path, &base_content).await;

        let mut unresolvable = file_node(&base_content);
        unresolvable.address = lore_base::types::Address::zero_context_hash(hash::hash_slice(
            b"a list nothing stored",
        ));

        let base = state_holding(&repository, &path, unresolvable, 1).await;
        let source = state_holding(&repository, &path, file_node(&source_content), 2).await;
        let current = state_holding(&repository, &path, unresolvable, 3).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .is_err(),
            "Nothing established means the file may hold local work"
        );

        record_time(&repository, &path).await;

        assert!(
            Box::pin(verify(&repository, &path, &base, &source, &current))
                .await
                .expect("the recorded time answers for the file")
                .is_some(),
            "The time recorded against the current revision spares the file the hash check"
        );
    }))
    .await;
}

/// A directory that cannot be materialized fails before the consumer can schedule the
/// following files. That failure must not prevent independent additions from being written.
#[tokio::test]
async fn sync_continues_after_a_materialization_error() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-sync-continue-");
        let repository = working_tree_repository(temp.path()).await;
        let blocked = RelativePath::new_from_initial_path("blocked").unwrap();
        write_working_file(&repository, &blocked, b"local file blocks directory").await;
        let mut changes = Vec::new();
        for (name, node) in [
            ("blocked", Node::new_zeroed()),
            (
                "first.txt",
                Node {
                    address: Default::default(),
                    ..file_node(b"")
                },
            ),
            (
                "last.txt",
                Node {
                    address: Default::default(),
                    ..file_node(b"")
                },
            ),
        ] {
            let path = RelativePath::new_from_initial_path(name).unwrap();
            let staged = state_holding(&repository, &path, node, 1).await;
            changes.push(NodeChange {
                action: FileAction::Add,
                flags: change::Flags::None,
                from: side(&repository, &staged, path.clone()),
                to: side(&repository, &staged, path),
            });
        }
        let operation = repository.file_system().begin_operation().await.unwrap();
        let result = realize_changes(
            repository.clone(),
            operation.clone(),
            Arc::new(changes.clone()),
            &[],
            None, /* No subtrees */
            None,
            false,
            None,
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        )
        .await;
        assert!(
            result.is_err(),
            "the obstructed directory must fail the operation"
        );
        for name in ["first.txt", "last.txt"] {
            let path = RelativePath::new_from_initial_path(name).unwrap();
            let info = operation.file_info(&path).await.unwrap();
            assert!(info.exists(), "available file {name} was not materialized");
            assert_eq!(info.size(), 0);
        }
    }))
    .await;
}

/// A directory deleted as a whole, handed over without the subtrees that expand it or beside a state
/// to stage it in, fails before anything is removed rather than deleting nothing below it.
#[tokio::test]
async fn a_subtree_change_without_its_subtrees_is_refused() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-subtree-without-subtrees-");
        let repository = working_tree_repository(temp.path()).await;
        let path = RelativePath::new_from_initial_path("gone").unwrap();
        let inner = RelativePath::new_from_initial_path("gone/inner.txt").unwrap();
        std::fs::create_dir(temp.path().join("gone")).expect("create the directory");
        write_working_file(&repository, &inner, b"inner").await;
        let current = state_holding(&repository, &path, Node::new_zeroed(), 1).await;
        let changes = vec![NodeChange {
            action: FileAction::Delete,
            flags: change::Flags::Subtree,
            from: side(&repository, &current, path.clone()),
            to: side(&repository, &current, path.clone()),
        }];
        let operation = repository.file_system().begin_operation().await.unwrap();
        let result = realize_changes(
            repository.clone(),
            operation.clone(),
            Arc::new(changes.clone()),
            &[],
            None, /* No subtrees */
            None,
            false,
            None, /* Not a merge */
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        )
        .await;
        assert!(
            result.is_err_and(|err| err.is_internal()),
            "A subtree change needs its subtrees"
        );
        let (_, subtrees) = state::diff_collect_subtrees(
            repository.clone(),
            current.state.clone(),
            repository.clone(),
            current.state.clone(),
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the subtrees of an empty diff");
        let staged = realize_changes(
            repository.clone(),
            operation.clone(),
            Arc::new(changes.clone()),
            &[],
            Some(subtrees),
            Some(State::new()),
            false,
            None, /* Not a merge */
            Some(&EmptiedDirectories::Excluded),
            false,
            Arc::default(),
        )
        .await;
        assert!(
            staged.is_err_and(|err| err.is_internal()),
            "A subtree change is never staged"
        );
        assert!(
            operation.file_info(&inner).await.unwrap().exists(),
            "Nothing below the directory may be removed"
        );
    }))
    .await;
}

/// The check of a deleted directory's working tree stops once another change has refused the
/// sync, rather than going on through a directory that holds no local work.
#[tokio::test]
async fn a_deleted_directory_check_stops_once_the_sync_is_refused() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-refused-stops-check-");
        let repository = working_tree_repository(temp.path()).await;
        let path = RelativePath::new_from_initial_path("gone").unwrap();
        let clean = RelativePath::new_from_initial_path("gone/clean.txt").unwrap();
        std::fs::create_dir(temp.path().join("gone")).expect("create the directory");
        write_working_file(&repository, &clean, b"clean").await;
        // An untracked file is a difference the check walks to, and keeps rather than refuses.
        let untracked = RelativePath::new_from_initial_path("gone/untracked.txt").unwrap();
        write_working_file(&repository, &untracked, b"untracked").await;
        let current = state_holding(&repository, &path, Node::new_zeroed(), 1).await;
        lore_revision::stage::stage_single_node(
            repository.clone(),
            current.state.clone(),
            clean.clone(),
            file_node(b"clean"),
            Arc::default(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("stage the file");
        let root = NodeMapping::root(repository.clone(), current.state.clone());
        let directory = root.node_at(&path).await;
        let check = async |refused: bool| {
            let mut change = NodeChange {
                action: FileAction::Delete,
                flags: change::Flags::None,
                from: NodeChangeState {
                    mapping: NodeMapping {
                        repository: repository.clone(),
                        state: current.state.clone(),
                        path: path.clone(),
                        node: directory.identity().node,
                    },
                    observed: None,
                    flags: NodeFlags::NoFlags,
                    address: Default::default(),
                    mode: 0,
                },
                to: side(&repository, &current, path.clone()),
            };
            let stats = Arc::new(lore_revision::revision::sync::SyncVerifyStats::default());
            stats
                .refused
                .store(refused, std::sync::atomic::Ordering::Relaxed);
            let operation = repository.file_system().begin_operation().await.unwrap();
            Box::pin(verify_filesystem(
                &mut change,
                repository.clone(),
                operation.read_operation().clone(),
                root.clone(),
                false,
                false,
                false,
                stats,
                FilterMode::Full,
                &IncomingChanges::new(Arc::default()),
            ))
            .await
        };

        assert_eq!(
            check(false)
                .await
                .expect("A clean directory may be deleted"),
            Verdict::Realize,
            "The directory holds no local work"
        );
        assert!(
            check(true)
                .await
                .is_err_and(|err| err.is_local_modifications()),
            "A refused sync stops the check"
        );
    }))
    .await;
}

/// A directory log reads back every path pushed to it, last first, across chunk boundaries and
/// where consecutive paths share a prefix that ends inside a character.
#[test]
fn a_directory_log_reads_back_every_path_last_first() {
    let mut log = DirectoryLog::default();
    let mut pushed = Vec::new();
    for index in 0..(2 * 4096 + 17) {
        // `é` and `è` share their first byte, so each path keeps part of a character of the last.
        let accent = if index % 2 == 0 { "é" } else { "è" };
        let path = RelativePath::new_from_initial_path(format!("top/{accent}{index}/below"))
            .expect("a valid path");
        log.push(&path, index as NodeID);
        pushed.push((path.as_str().to_string(), index as NodeID));
    }

    let mut reader = log.into_rev_reader();
    let mut read = Vec::new();
    while let Some((path, node)) = reader.next() {
        read.push((path.as_str().to_string(), node));
    }
    pushed.reverse();
    assert_eq!(read, pushed);
}

/// A verification refused for local modifications marks the sync refused, which stops the check
/// of a deleted directory still running, and any other failure doesn't; the first failure is the
/// one answered either way.
#[test]
fn only_a_refusal_for_local_modifications_marks_the_verification_refused() {
    use std::sync::atomic::Ordering;

    use lore_base::error::LocalModifications;
    use lore_revision::revision::sync::SyncVerifyStats;

    let stats = SyncVerifyStats::default();
    let mut failure = None;
    record_verify_failure(&stats, &mut failure, SyncError::internal("unreadable node"));
    assert!(
        !stats.refused.load(Ordering::Relaxed),
        "An internal failure refuses nothing"
    );
    record_verify_failure(&stats, &mut failure, LocalModifications.into());
    assert!(
        stats.refused.load(Ordering::Relaxed),
        "Local modifications refuse the sync"
    );
    assert!(
        failure.is_some_and(|err| err.is_internal()),
        "The first failure is the one answered"
    );
}

/// The delete of a directory deleted as a whole is boxed, so the delete of listed changes, which
/// every realize awaits, doesn't hold its walk.
#[tokio::test]
async fn the_deletes_of_a_realize_hold_no_whole_directory_delete() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-subtree-delete-size-");
        let repository = working_tree_repository(temp.path()).await;
        let path = RelativePath::new_from_initial_path("gone").unwrap();
        let current = state_holding(&repository, &path, Node::new_zeroed(), 1).await;
        let (_, subtrees) = state::diff_collect_subtrees(
            repository.clone(),
            current.state.clone(),
            repository.clone(),
            current.state.clone(),
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the subtrees of an empty diff");
        let change = NodeChange {
            action: FileAction::Delete,
            flags: change::Flags::Subtree,
            from: side(&repository, &current, path.clone()),
            to: side(&repository, &current, path.clone()),
        };
        let context = Arc::new(DeleteContext {
            repository: repository.clone(),
            operation: repository.file_system().begin_operation().await.unwrap(),
            state_stage: None,
            dry_run: true,
            merge_current: None,
            stats: Arc::default(),
            cancellation: lore_revision::runtime::CancellationCheck::current(),
        });
        let changes = [change];
        let listed = realize_changes_delete(&context, &changes, &[], Some(&subtrees));
        let whole = realize_subtree_delete(&context, &changes[0], &subtrees, &[], &[]);
        assert!(
            size_of_val(&listed) < size_of_val(&whole),
            "the deletes hold {} bytes beside the {} of a whole-directory delete",
            size_of_val(&listed),
            size_of_val(&whole)
        );
    }))
    .await;
}

/// The task deleting a file below a directory deleted as a whole holds its change once, beside the
/// removal it awaits.
#[tokio::test]
async fn a_file_delete_task_holds_its_change_once() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-delete-below-size-");
        let repository = working_tree_repository(temp.path()).await;
        let path = RelativePath::new_from_initial_path("file.txt").unwrap();
        let current = state_holding(&repository, &path, Node::new_zeroed(), 1).await;
        let change = NodeChange {
            action: FileAction::Delete,
            flags: change::Flags::None,
            from: side(&repository, &current, path.clone()),
            to: side(&repository, &current, path.clone()),
        };
        let context = Arc::new(DeleteContext {
            repository: repository.clone(),
            operation: repository.file_system().begin_operation().await.unwrap(),
            state_stage: None,
            dry_run: true,
            merge_current: None,
            stats: Arc::default(),
            cancellation: lore_revision::runtime::CancellationCheck::current(),
        });
        let removal = size_of_val(&remove_file(&context, &change, &[]));
        let task = delete_below(context.clone(), change.clone());
        assert!(
            size_of_val(&task) < removal + 2 * size_of::<NodeChange>(),
            "the task holds {} bytes beside a removal of {} and a change of {}",
            size_of_val(&task),
            removal,
            size_of::<NodeChange>()
        );
    }))
    .await;
}

/// The task verifying a change of a sync holds its change once, beside the verify it awaits.
#[tokio::test]
async fn a_sync_verify_task_holds_its_change_once() {
    Box::pin(with_execution(async {
        let temp = lore_base::test_util::TempDir::new("lore-sync-verify-size-");
        let repository = working_tree_repository(temp.path()).await;
        let path = RelativePath::new_from_initial_path("file.txt").unwrap();
        let current = state_holding(&repository, &path, Node::new_zeroed(), 1).await;
        let mut change = NodeChange {
            action: FileAction::Keep,
            flags: change::Flags::None,
            from: side(&repository, &current, path.clone()),
            to: side(&repository, &current, path.clone()),
        };
        let args = Arc::new(SyncVerifyArgs {
            changes: Arc::new(vec![change.clone()]),
            repository_current: repository.clone(),
            operation: repository.file_system().begin_operation().await.unwrap(),
            current: NodeMapping::root(repository.clone(), current.state.clone()),
            options: Arc::default(),
            carries_modes: true,
        });
        let incoming = Arc::new(IncomingChanges::new(args.changes.clone()));
        let task = verify_sync_change(
            args.clone(),
            0,
            change.clone(),
            Arc::default(),
            incoming.clone(),
        );
        let verify = size_of_val(&verify_filesystem(
            &mut change,
            args.repository_current.clone(),
            args.operation.read_operation().clone(),
            args.current.clone(),
            false,
            false,
            false,
            Arc::default(),
            FilterMode::Full,
            &incoming,
        ));
        assert!(
            size_of_val(&task) < verify + 2 * size_of::<NodeChange>(),
            "the task holds {} bytes beside a verify of {} and a change of {}",
            size_of_val(&task),
            verify,
            size_of::<NodeChange>()
        );
    }))
    .await;
}

/// A move whose rename is refused, in a realize that resets, is realized by writing the node at its
/// destination, which is removed first unless it names the source's own entry or cannot be told
/// from it. On a file system
/// that folds case a case-only move's destination is its source, which for a directory holds every
/// child the move carries; elsewhere it is an entry of its own, removed as any other destination
/// is. A move that keeps its destination is counted, with the first, for the realize's warning.
#[tokio::test]
async fn a_refused_move_removes_its_destination_unless_it_is_the_source() {
    Box::pin(with_execution(async {
        let (immutable_store, mutable_store, _) =
            test_store_create().await.expect("Making test stores");
        let cases = [
            (TestIdentity::Folded, "dir", &[][..]),
            (TestIdentity::Exact, "dir", &["dir"][..]),
            (TestIdentity::Folded, "other", &["other"][..]),
            (TestIdentity::NamesNothing, "dir", &["dir"][..]),
            (TestIdentity::Fails, "other", &[][..]),
        ];
        for (identity, to, removed) in cases {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let filesystem =
                Arc::new(TestFilesystemProvider::reading(dir.path()).with_identity(identity));
            let repository = test_repository_over(
                immutable_store.clone(),
                mutable_store.clone(),
                filesystem.clone(),
            );
            let state = State::new();
            let node = add_clean(&repository, &state, ROOT_NODE, (directory, "dir")).await;
            let side = |path: &str| NodeChangeState {
                mapping: NodeMapping {
                    repository: repository.clone(),
                    state: state.clone(),
                    path: relative(path),
                    node,
                },
                observed: None,
                flags: NodeFlags::NoFlags,
                address: Default::default(),
                mode: 0,
            };
            let change = NodeChange {
                action: FileAction::Move,
                flags: change::Flags::None,
                from: side("Dir"),
                to: side(to),
            };
            let stats = Arc::new(SyncRealizeStats::default());
            let operation = repository.file_system().begin_operation().await.unwrap();
            realize_changes(
                repository.clone(),
                operation,
                Arc::new(vec![change]),
                &[],
                None, /* No subtrees */
                None,
                false,
                None,
                Some(&EmptiedDirectories::Excluded),
                true,
                stats.clone(),
            )
            .await
            .expect("a refused rename is realized by writing the node");

            let context = format!("the move of Dir to {to} answered {identity:?}");
            assert_eq!(filesystem.removed.lock().as_slice(), removed, "{context}");
            let kept = removed
                .is_empty()
                .then(|| ("Dir".to_string(), to.to_string()));
            assert_eq!(
                (
                    stats.kept_renames.count.load(Ordering::Relaxed),
                    stats
                        .kept_renames
                        .first
                        .get()
                        .map(|kept| (kept.from.to_string(), kept.to.to_string())),
                ),
                (usize::from(kept.is_some()), kept),
                "{context}"
            );
        }
    }))
    .await;
}

/// A move to another spelling of its name whose rename is refused, the working tree holding the two
/// spellings apart, and whose replacing rename is then refused too, as it is where what the
/// destination holds changed since the verify: in a realize neither forced nor resetting, the
/// realize fails with the replacing rename's error and removes nothing; in a realize that resets,
/// it removes the destination and writes the node there.
#[tokio::test]
async fn a_refused_respelling_removes_its_destination_only_where_the_realize_resets() {
    Box::pin(with_execution(async {
        let (immutable_store, mutable_store, _) =
            test_store_create().await.expect("Making test stores");
        for resets in [false, true] {
            let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
            let filesystem = Arc::new(
                TestFilesystemProvider::reading(dir.path()).with_refused_renames(|asked| {
                    Some(if asked == 1 {
                        lore_base::error::FileNotFound {
                            resource: "dir".to_string(),
                        }
                        .into()
                    } else {
                        lore_revision::fs::filesystem_provider::FsError::internal("Rename refused")
                    })
                }),
            );
            let repository = test_repository_over(
                immutable_store.clone(),
                mutable_store.clone(),
                filesystem.clone(),
            );
            let state = State::new();
            let node = add_clean(&repository, &state, ROOT_NODE, (directory, "dir")).await;
            let side = |path: &str| NodeChangeState {
                mapping: NodeMapping {
                    repository: repository.clone(),
                    state: state.clone(),
                    path: relative(path),
                    node,
                },
                observed: None,
                flags: NodeFlags::NoFlags,
                address: Default::default(),
                mode: 0,
            };
            let change = NodeChange {
                action: FileAction::Move,
                flags: change::Flags::None,
                from: side("Dir"),
                to: side("dir"),
            };
            let operation = repository.file_system().begin_operation().await.unwrap();
            let realized = realize_changes(
                repository.clone(),
                operation,
                Arc::new(vec![change]),
                &[],
                None, /* No subtrees */
                None,
                false,
                None,
                Some(&EmptiedDirectories::Excluded),
                resets,
                Arc::default(),
            )
            .await;

            if resets {
                assert!(realized.is_ok(), "{realized:?}");
                assert_eq!(filesystem.removed.lock().as_slice(), ["dir"]);
            } else {
                assert!(
                    realized.as_ref().is_err_and(SyncError::is_file_not_found),
                    "{realized:?}"
                );
                assert!(filesystem.removed.lock().is_empty());
            }
        }
    }))
    .await;
}

/// A state holding the empty `files` and the empty `directories`, with every directory on their
/// paths staged before them, unfiltered as a revision is. An empty file is written without reading
/// a store.
async fn tree_holding(
    repository: &Arc<RepositoryContext>,
    files: &[&str],
    directories: &[&str],
) -> Arc<State> {
    let state = State::new();
    state.set_revision(lore_base::types::Hash::from([2; 32]));
    let mut staged = std::collections::BTreeSet::new();
    for path in files.iter().chain(directories) {
        for (end, _) in path.match_indices('/') {
            staged.insert((path[..end].to_owned(), true));
        }
        staged.insert((path.to_string(), directories.contains(path)));
    }
    for (path, is_directory) in staged {
        let node = if is_directory {
            Node::new_zeroed()
        } else {
            Node {
                address: Default::default(),
                ..file_node(b"")
            }
        };
        lore_revision::stage::stage_single_node(
            repository.clone(),
            state.clone(),
            relative(&path),
            node,
            Arc::default(),
            None,
            FilterMode::empty(),
        )
        .await
        .expect("stage the node");
    }
    state
}

/// The delete of the file at `path`, which is all [`remove_emptied_directories`] reads of it.
fn file_delete_at(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
) -> NodeChange {
    let from = NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: relative(path),
            node: INVALID_NODE,
        },
        observed: None,
        flags: NodeFlags::File,
        address: Default::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Delete,
        flags: change::Flags::None,
        to: from.invalid(relative(path)),
        from,
    }
}

/// The directories below `root`, sorted.
fn directories_below(root: &std::path::Path) -> Vec<String> {
    let mut directories = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.ends_with(".lore") {
                let relative = path.strip_prefix(root).unwrap();
                directories.push(relative.to_string_lossy().replace('\\', "/"));
                pending.push(path);
            }
        }
    }
    directories.sort();
    directories
}

/// One case of [`remove_emptied_directories`]: the view the working tree is under, the tree the
/// target revision holds, the files deleted, written and moved, what the working tree holds once
/// the deletes are done, which directories the realize removes, and the directories the working
/// tree holds after the removal.
struct Removal {
    view: &'static [&'static str],
    target_files: &'static [&'static str],
    target_empty: &'static [&'static str],
    deleted: &'static [&'static str],
    /// The deletes and move sources beside which the walk found a file the view keeps.
    kept_beside: &'static [&'static str],
    /// The files added, a path ending in `/` adding a directory and one starting with `~`
    /// modifying a file.
    written: &'static [&'static str],
    /// The files moved, each from its source to its destination.
    moved: &'static [(&'static str, &'static str)],
    on_disk: &'static [&'static str],
    local_files: &'static [&'static str],
    emptied: EmptiedDirectories,
    left: &'static [&'static str],
}

/// The directories the working tree of `case` holds after [`remove_emptied_directories`] at the
/// root, and the directories it tried to remove, in the order it tried them.
async fn directories_left(case: &Removal) -> (Vec<String>, Vec<String>) {
    let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
    let mut filter = Filter::default();
    for rule in case.view {
        match rule.strip_prefix('!') {
            Some(included) => filter.view.add_inclusion(included).unwrap(),
            None => filter.view.add_exclusion(rule).unwrap(),
        }
    }
    let provider = Arc::new(TestFilesystemProvider::reading(dir.path()));
    let repository = working_tree_repository_over(dir.path(), filter, Some(provider.clone())).await;
    let target = tree_holding(&repository, case.target_files, case.target_empty).await;
    for directory in case.on_disk {
        std::fs::create_dir_all(dir.path().join(directory)).unwrap();
    }
    for file in case.local_files {
        write_working_files(&repository, &[(file, b"local")]).await;
    }
    let mut changes: Vec<NodeChange> = case
        .deleted
        .iter()
        .map(|path| {
            let mut delete = file_delete_at(&repository, &target, path);
            if case.kept_beside.contains(path) {
                delete.flags = change::Flags::KeptBeside;
            }
            delete
        })
        .chain(case.written.iter().map(|written| {
            let (action, path) = match written.strip_prefix('~') {
                Some(modified) => (FileAction::Keep, modified),
                None => (FileAction::Add, *written),
            };
            let directory = path.strip_suffix('/');
            let mut write = file_delete_at(&repository, &target, directory.unwrap_or(path));
            write.action = action;
            std::mem::swap(&mut write.from, &mut write.to);
            if directory.is_some() {
                write.to.flags = NodeFlags::NoFlags;
            }
            if action == FileAction::Keep {
                write.flags = change::Flags::Modify;
                write.from = write.to.clone();
            }
            write
        }))
        .chain(case.moved.iter().map(|(from, to)| {
            let mut moved = file_delete_at(&repository, &target, from);
            if case.kept_beside.contains(from) {
                moved.flags = change::Flags::KeptBeside;
            }
            moved.action = FileAction::Move;
            moved.to = moved.from.clone();
            moved.to.mapping.path = relative(to);
            moved
        }))
        .collect();
    change::sort_by_path(&mut changes);
    let operation = repository.file_system().begin_operation().await.unwrap();
    remove_emptied_directories(
        &operation,
        &repository,
        &changes,
        &RelativePath::new(),
        &case.emptied,
        &Arc::default(),
        &lore_revision::runtime::CancellationCheck::default(),
    )
    .await
    .expect("nothing cancels the removal");
    let attempted = provider.empty_directory_removals.lock().clone();
    (directories_below(dir.path()), attempted)
}

/// A change of view removes each directory its deletes leave empty, whether or not the new view
/// keeps it, such as `a/b` and `a/c` under `*.txt`, `a` under `/a/**`, and `foo/bar/something`
/// under `/foo/`, `!/foo/bar/`, `/foo/bar/something/specific/`. It keeps one holding a local file,
/// and one beside whose delete the walk found the directory stays, as the revision holds it empty.
/// Without a change of view, as in a merge, the realize removes only directories a view that
/// re-includes below an excluded directory excludes, and a reset keeps every directory the view
/// keeps.
#[tokio::test]
async fn a_view_change_removes_the_directories_its_deletes_empty() {
    let base = Removal {
        view: &["/a/b/"],
        target_files: &["a/b/x.txt"],
        target_empty: &[],
        deleted: &["a/b/x.txt"],
        kept_beside: &[],
        written: &[],
        moved: &[],
        on_disk: &["a/b"],
        local_files: &[],
        emptied: EmptiedDirectories::Target,
        left: &["a"],
    };
    let cases = [
        Removal {
            view: &["*.txt"],
            target_files: &["a/b/x.txt", "a/c/y.txt"],
            deleted: &["a/b/x.txt", "a/c/y.txt"],
            on_disk: &["a/b", "a/c"],
            left: &[],
            ..base
        },
        Removal {
            view: &["*.txt"],
            target_files: &["a/b/x.txt", "a/c/y.txt"],
            deleted: &["a/b/x.txt", "a/c/y.txt"],
            on_disk: &["a/b", "a/c"],
            emptied: EmptiedDirectories::Reset,
            left: &["a", "a/b", "a/c"],
            ..base
        },
        Removal {
            view: &["*.bat"],
            target_files: &[],
            target_empty: &["a/b"],
            kept_beside: &["a/b/x.txt"],
            left: &["a", "a/b"],
            ..base
        },
        Removal {
            target_files: &["a/b/x.txt", "a/c/y.txt"],
            on_disk: &["a/b", "a/c"],
            left: &["a", "a/c"],
            ..base
        },
        Removal {
            local_files: &["a/b/local.dat"],
            left: &["a", "a/b"],
            ..base
        },
        Removal {
            view: &["/a/**"],
            left: &[],
            ..base
        },
        Removal {
            view: &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            target_files: &[
                "foo/top.txt",
                "foo/bar/b.txt",
                "foo/bar/something/specific/s.txt",
            ],
            deleted: &["foo/top.txt", "foo/bar/something/specific/s.txt"],
            on_disk: &["foo/bar/something/specific"],
            local_files: &["foo/bar/b.txt"],
            left: &["foo", "foo/bar"],
            ..base
        },
        Removal {
            view: &["**", "!/a/c/y.txt"],
            target_files: &["a/b/x.txt", "a/c/y.txt"],
            on_disk: &["a/b", "a/c"],
            emptied: EmptiedDirectories::Excluded,
            left: &["a", "a/c"],
            ..base
        },
        Removal {
            emptied: EmptiedDirectories::Excluded,
            left: &["a", "a/b"],
            ..base
        },
    ];
    for (index, case) in cases.iter().enumerate() {
        let (left, _) = Box::pin(with_execution(directories_left(case))).await;
        assert_eq!(left, case.left, "case {index}");
    }
}

/// A context over the working tree at `path` for each view in `views`, all over one pair of
/// in-memory stores, each view's lines read as a view file reads them.
async fn contexts_under_views(
    path: &std::path::Path,
    views: &[&[&str]],
) -> Vec<Arc<RepositoryContext>> {
    use crate::helper::RepositoryContextCreationArgsExt;
    let (immutable_store, mutable_store, _) = test_store_create().await.expect("the stores");
    views
        .iter()
        .map(|view| {
            Arc::new(RepositoryContext::new(
                crate::helper::default_repository_creation_args(
                    immutable_store.clone(),
                    mutable_store.clone(),
                )
                .with_path(path)
                .with_filter(Arc::new(crate::helper::test_filter(&[], view))),
            ))
        })
        .collect()
}

/// Syncs the working tree `current` stands on from `from` to `to`, leaving it as `target` holds it,
/// as a sync to `to` with `view` named does.
async fn sync_between(
    current: &Arc<RepositoryContext>,
    target: &Arc<RepositoryContext>,
    from: &Arc<State>,
    to: &Arc<State>,
    view: Option<&str>,
) {
    let operation = target.file_system().begin_operation().await.unwrap();
    Box::pin(realize_state(
        current.clone(),
        target.clone(),
        operation.clone(),
        from.clone(),
        to.clone(),
        SyncOptions {
            view: view.map(std::path::PathBuf::from),
            ..SyncOptions::default()
        },
    ))
    .await
    .expect("the sync");
    operation.finalize().await.expect("the operation's end");
}

/// A sync creates a directory only as the parent of what it places, or for itself where the view
/// keeps it and the revision holds it empty: under `/drop/**/*.txt`, which leaves out every file
/// below `drop` and no directory, it creates none of the directories those files sit in, and
/// creates `drop/e`, which the revision holds empty, with `drop` above it.
#[tokio::test]
async fn a_sync_creates_no_directory_whose_files_the_view_leaves_out() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-sparse-");
        let contexts = contexts_under_views(dir.path(), &[&["/drop/**/*.txt"]]).await;
        let repository = &contexts[0];
        let empty = tree_holding(repository, &[], &[]).await;
        let tree = tree_holding(
            repository,
            &["drop/a/x.txt", "drop/b/c/y.txt", "keep/k.txt"],
            &["drop/e"],
        )
        .await;

        sync_between(repository, repository, &empty, &tree, None).await;

        assert_eq!(
            (
                directories_below(dir.path()),
                dir.path().join("keep/k.txt").is_file()
            ),
            (vec!["drop".into(), "drop/e".into(), "keep".into()], true)
        );
    }))
    .await;
}

/// A sync that deletes the last file the view keeps in a directory removes the directory where
/// the revision holds nothing else the view places there: `a`, which keeps a `.bat` file the view
/// leaves out, and `e/f` with `e` above it. It keeps `c`, which the revision holds empty, and `g`,
/// whose file stays. It creates `p`, which the revision empties of what the view leaves out, and
/// removes `q`, empty before and holding only what the view leaves out after.
#[tokio::test]
async fn a_sync_removes_a_directory_it_deletes_the_last_kept_file_of() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-sparse-");
        let contexts = contexts_under_views(dir.path(), &[&["*.bat"]]).await;
        let repository = &contexts[0];
        let empty = tree_holding(repository, &[], &[]).await;
        let from = tree_holding(
            repository,
            &[
                "a/k.txt",
                "a/x.bat",
                "c/k.txt",
                "e/f/k.txt",
                "e/f/x.bat",
                "g/k.txt",
                "p/x.bat",
            ],
            &["q"],
        )
        .await;
        let to = tree_holding(
            repository,
            &["a/x.bat", "e/f/x.bat", "g/k.txt", "q/x.bat"],
            &["c", "p"],
        )
        .await;
        sync_between(repository, repository, &empty, &from, None).await;
        assert_eq!(
            directories_below(dir.path()),
            ["a", "c", "e", "e/f", "g", "q"],
            "the first sync creates the parents of the kept files and the empty q"
        );

        sync_between(repository, repository, &from, &to, None).await;

        assert_eq!(directories_below(dir.path()), ["c", "g", "p"]);
    }))
    .await;
}

/// Widening the view creates the directories of the files it brings in with them, and narrowing it
/// again removes each directory it leaves holding nothing the view places, keeping `drop`, above
/// the empty `drop/e` the revision holds.
#[tokio::test]
async fn a_change_of_view_creates_and_removes_directories_with_their_files() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-sparse-");
        let narrow: &[&str] = &["/drop/**/*.txt"];
        let contexts = contexts_under_views(dir.path(), &[narrow, &[], narrow]).await;
        let (narrow, wide, narrow_again) = (&contexts[0], &contexts[1], &contexts[2]);
        let empty = tree_holding(narrow, &[], &[]).await;
        let tree = tree_holding(
            narrow,
            &["drop/a/x.txt", "drop/b/c/y.txt", "keep/k.txt"],
            &["drop/e"],
        )
        .await;
        sync_between(narrow, narrow, &empty, &tree, None).await;

        sync_between(narrow, wide, &tree, &tree, Some("wide")).await;
        assert_eq!(
            (
                directories_below(dir.path()),
                dir.path().join("drop/a/x.txt").is_file(),
                dir.path().join("drop/b/c/y.txt").is_file(),
            ),
            (
                vec![
                    "drop".into(),
                    "drop/a".into(),
                    "drop/b".into(),
                    "drop/b/c".into(),
                    "drop/e".into(),
                    "keep".into(),
                ],
                true,
                true
            ),
            "widening writes the files with their directories"
        );

        sync_between(wide, narrow_again, &tree, &tree, Some("narrow")).await;
        assert_eq!(
            directories_below(dir.path()),
            ["drop", "drop/e", "keep"],
            "narrowing removes the directories it empties"
        );
    }))
    .await;
}

/// Under one view, a sync to another revision removes each directory its deletes leave empty,
/// as cloning that revision does, and keeps one holding a local file and one a file write lands
/// in. It tries none beside a delete or a move's source the walk found the directory stays beside,
/// nor one above a directory that stays, and with no view it tries none. A directory added, which
/// only what lands in it creates, keeps nothing above it, nor does one missing from the disk.
#[tokio::test]
async fn a_sync_under_one_view_removes_the_directories_cloning_does_not_create() {
    let base = Removal {
        view: &["/*/", "!/*/**/*.txt"],
        target_files: &["a/b/y.bat", "top.txt"],
        target_empty: &[],
        deleted: &["a/b/x.txt"],
        kept_beside: &[],
        written: &[],
        moved: &[],
        on_disk: &["a/b"],
        local_files: &[],
        emptied: EmptiedDirectories::Unplaced,
        left: &[],
    };
    let cases: [(Removal, &[&str]); 14] = [
        (
            Removal {
                target_files: &["a/b/z.bat"],
                deleted: &["a/x.txt", "a/b/c/y.txt"],
                on_disk: &["a"],
                ..base
            },
            &["a/b/c", "a/b", "a"],
        ),
        (
            Removal {
                target_files: &["a/sub/y.bat"],
                deleted: &["a/x.txt"],
                written: &["a/sub/"],
                on_disk: &["a"],
                ..base
            },
            &["a"],
        ),
        (
            Removal {
                view: &["/*/", "!/*/**/*.txt", "!/a/sub/"],
                target_files: &["a/sub/y.bat"],
                deleted: &["a/x.txt"],
                written: &["a/sub/", "a/sub/y.bat"],
                on_disk: &["a"],
                left: &["a"],
                ..base
            },
            &[],
        ),
        (
            Removal {
                target_files: &["a/b/y.bat", "a/b/z.txt", "c/x.txt"],
                deleted: &[],
                moved: &[("a/b/x.txt", "c/x.txt")],
                kept_beside: &["a/b/x.txt"],
                on_disk: &["a/b", "c"],
                local_files: &["a/b/z.txt"],
                left: &["a", "a/b", "c"],
                ..base
            },
            &[],
        ),
        (
            Removal {
                target_files: &["a/b/y.bat", "a/b/z.txt"],
                kept_beside: &["a/b/x.txt"],
                local_files: &["a/b/z.txt"],
                left: &["a", "a/b"],
                ..base
            },
            &[],
        ),
        (Removal { ..base }, &["a/b", "a"]),
        (
            Removal {
                target_files: &["a/b/c/y.bat", "a/k.bat"],
                deleted: &["a/b/c/x.txt"],
                on_disk: &["a/b/c"],
                ..base
            },
            &["a/b/c", "a/b", "a"],
        ),
        (
            Removal {
                local_files: &["a/b/local.dat"],
                left: &["a", "a/b"],
                ..base
            },
            &["a/b"],
        ),
        (
            Removal {
                view: &["/*/", "!/*/**/*.txt", "!/a/b/"],
                kept_beside: &["a/b/x.txt"],
                left: &["a", "a/b"],
                ..base
            },
            &[],
        ),
        (
            Removal {
                view: &["/z/", "!/z/*.txt"],
                kept_beside: &["a/b/x.txt"],
                left: &["a", "a/b"],
                ..base
            },
            &[],
        ),
        (
            Removal {
                view: &["*.bat"],
                ..base
            },
            &["a/b", "a"],
        ),
        (
            Removal {
                written: &["a/b/z.txt"],
                left: &["a", "a/b"],
                ..base
            },
            &[],
        ),
        (
            Removal {
                target_files: &["a/b/c/y.bat", "a/b/d/y.bat"],
                deleted: &["a/b/c/x.txt", "a/b/d/x.txt"],
                on_disk: &["a/b/c", "a/b/d"],
                local_files: &["a/b/c/local.dat"],
                left: &["a", "a/b", "a/b/c"],
                ..base
            },
            &["a/b/d", "a/b/c"],
        ),
        (
            Removal {
                view: &[],
                left: &["a", "a/b"],
                ..base
            },
            &[],
        ),
    ];
    for (index, (case, attempted)) in cases.iter().enumerate() {
        let (left, tried) = Box::pin(with_execution(directories_left(case))).await;
        assert!(
            left == case.left && tried == *attempted,
            "case {index}: left {left:?}, tried {tried:?}"
        );
    }
}

/// Under one view, the directories above a delete in a linked tree stay, as the link's mount
/// does, also where the link leads back into the instance's own repository and the view excludes
/// them.
#[tokio::test]
async fn a_sync_under_one_view_keeps_the_directories_above_a_delete_in_a_linked_tree() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let mut filter = Filter::default();
        filter.view.add_exclusion("**").unwrap();
        filter.view.add_inclusion("*.txt").unwrap();
        let provider = Arc::new(TestFilesystemProvider::reading(dir.path()));
        let repository =
            working_tree_repository_over(dir.path(), filter, Some(provider.clone())).await;
        let state = tree_holding(&repository, &["top.txt"], &[]).await;
        std::fs::create_dir_all(dir.path().join("lnk/back/d")).unwrap();
        let linked = Arc::new(repository.to_link_context(repository.id).await);
        let changes = [file_delete_at(&linked, &state, "lnk/back/d/x.txt")];
        let operation = repository.file_system().begin_operation().await.unwrap();

        remove_emptied_directories(
            &operation,
            &repository,
            &changes,
            &RelativePath::new(),
            &EmptiedDirectories::Unplaced,
            &Arc::default(),
            &lore_revision::runtime::CancellationCheck::default(),
        )
        .await
        .expect("nothing cancels the removal");

        assert_eq!(
            (
                directories_below(dir.path()),
                provider.empty_directory_removals.lock().clone()
            ),
            (
                vec![
                    "lnk".to_string(),
                    "lnk/back".to_string(),
                    "lnk/back/d".to_string()
                ],
                Vec::new()
            )
        );
    }))
    .await;
}

/// A move out of a directory the new view excludes leaves it empty, and the realize removes it
/// once the move is done, with the directories above it.
#[tokio::test]
async fn a_view_change_removes_an_excluded_directory_a_move_empties() {
    let case = Removal {
        view: &["/old/", "!/old/sub/f.txt"],
        target_files: &["new/f.txt"],
        target_empty: &["old/sub"],
        deleted: &[],
        kept_beside: &[],
        written: &[],
        moved: &[("old/sub/f.txt", "new/f.txt")],
        on_disk: &["old/sub", "new"],
        local_files: &["new/f.txt"],
        emptied: EmptiedDirectories::Target,
        left: &["new"],
    };
    let (left, tried) = Box::pin(with_execution(directories_left(&case))).await;
    assert_eq!(
        (left, tried),
        (
            vec!["new".to_string()],
            vec!["old/sub".to_string(), "old".to_string()]
        )
    );
}

/// Below a link's mount, a change of view removes the directories in the linked tree that the new
/// view excludes, but not the mount, which stands for the link.
#[tokio::test]
async fn a_view_change_removes_directories_below_a_link_mount_but_not_the_mount() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let mut filter = Filter::default();
        filter.view.add_exclusion("b/").unwrap();
        let repository = working_tree_repository_filtered(dir.path(), filter).await;
        let (state, _) =
            linked_plugin_tree(&repository, SOURCE, &[("b/x.txt", b"x"), ("s.bat", b"s")]).await;
        std::fs::create_dir_all(dir.path().join(SOURCE).join("b")).unwrap();
        let linked = repository.to_link_context(repository.id).await;
        let changes = [file_delete_at(
            &linked,
            &state,
            &format!("{SOURCE}/b/x.txt"),
        )];
        let operation = repository.file_system().begin_operation().await.unwrap();

        remove_emptied_directories(
            &operation,
            &repository,
            &changes,
            &RelativePath::new(),
            &EmptiedDirectories::Target,
            &Arc::default(),
            &lore_revision::runtime::CancellationCheck::default(),
        )
        .await
        .expect("nothing cancels the removal");

        assert_eq!(directories_below(dir.path()), [PLUGIN, SOURCE]);
    }))
    .await;
}

/// Below a layer's mount, a change of view removes the directories the new view excludes, but not
/// the mount, which stands for the layer.
#[tokio::test]
async fn a_view_change_removes_directories_below_a_layer_mount_but_not_the_mount() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let mut filter = Filter::default();
        filter.view.add_exclusion("/layer/b/").unwrap();
        let repository = working_tree_repository_filtered(dir.path(), filter).await;
        let layered = tree_holding(&repository, &["src/b/x.txt", "src/c/y.txt"], &[]).await;
        std::fs::create_dir_all(dir.path().join("layer/b")).unwrap();
        let changes = [file_delete_at(&repository, &layered, "layer/b/x.txt")];
        let operation = repository.file_system().begin_operation().await.unwrap();

        remove_emptied_directories(
            &operation,
            &repository,
            &changes,
            &relative("layer"),
            &EmptiedDirectories::Target,
            &Arc::default(),
            &lore_revision::runtime::CancellationCheck::default(),
        )
        .await
        .expect("nothing cancels the removal");

        assert_eq!(directories_below(dir.path()), ["layer"]);
    }))
    .await;
}

/// A delete and an add of one file coalesce into a move that keeps the delete's mark of a kept file
/// beside it.
#[tokio::test]
async fn a_coalesced_move_keeps_the_mark_of_a_kept_file_beside_its_source() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let state = State::new();
        let identity = lore_base::types::Context::from(uuid::Uuid::now_v7());
        let mut delete = file_delete_at(&repository, &state, "a/x.txt");
        delete.from.address.context = identity;
        delete.flags = change::Flags::KeptBeside;
        let mut add = file_delete_at(&repository, &state, "c/x.txt");
        add.action = FileAction::Add;
        std::mem::swap(&mut add.from, &mut add.to);
        add.to.address.context = identity;
        let mut changes = vec![delete, add];

        state::detect_and_coalesce_moves(&mut changes);

        assert_eq!(
            changes
                .iter()
                .map(|change| (
                    change.action,
                    change.flags.contains(change::Flags::KeptBeside)
                ))
                .collect::<Vec<_>>(),
            [(FileAction::Move, true)]
        );
    }))
    .await;
}

/// Staging a delete, or a move from, a path below a link fails as an internal error and stages
/// nothing in the tree searched: the lookup crosses the link and names a node of the linked tree.
#[tokio::test]
async fn staging_a_change_below_a_link_fails_and_stages_nothing() {
    Box::pin(with_execution(async {
        let (immutable, mutable, _execution) =
            test_store_create().await.expect("making test stores");
        let repository = in_memory::repository(immutable, mutable);
        let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
        let pin = in_memory::linked_revision_holding(&repository, linked_id, &["x.txt"]).await;
        let state = State::new();
        let link = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::link_node("lib", linked_id, pin),
            "lib",
        )
        .await;
        let other = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("other.txt"),
            "other.txt",
        )
        .await;
        let side = |path: &str| {
            NodeChangeState::absent(
                repository.clone(),
                state.clone(),
                RelativePath::new_from_initial_path(path).expect("the path"),
            )
        };
        let flags_of = async || {
            let mut flags = Vec::new();
            for node in [link, other] {
                flags.push(
                    state
                        .node(repository.clone(), node)
                        .await
                        .expect("the node")
                        .flags,
                );
            }
            flags
        };
        let staged_before = flags_of().await;

        let delete = NodeChange {
            action: FileAction::Delete,
            flags: change::Flags::None,
            from: side("lib/x.txt"),
            to: side("lib/x.txt"),
        };
        let refused = stage_realized_delete(&repository, &state, &delete, true)
            .await
            .expect_err("the delete lies below the link");
        assert!(refused.is_internal(), "{refused:?}");
        let moved = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side("lib/x.txt"),
            to: side("moved.txt"),
        };
        let refused = stage_realized_change(&repository, &state, &moved, file("moved.txt"), true)
            .await
            .expect_err("the move's source lies below the link");
        assert!(refused.is_internal(), "{refused:?}");

        assert_eq!(flags_of().await, staged_before);
    }))
    .await;
}

/// A realized delete of a link takes the row of the repository the deleted link node links out of
/// the registry, whatever the change's source side names: another repository's link, or a file.
#[tokio::test]
async fn a_realized_delete_of_a_link_drops_the_row_of_the_repository_it_links() {
    Box::pin(with_execution(async {
        let (immutable, mutable, _execution) =
            test_store_create().await.expect("making test stores");
        let repository = in_memory::repository(immutable, mutable);
        let other = RepositoryId::from(uuid::Uuid::now_v7());
        for from_flags in [NodeFlags::Link, NodeFlags::File] {
            let (state, linked, _, b) =
                in_memory::linking_twice(&repository, lore_base::types::Hash::from_u64(1)).await;
            let mut from = NodeChangeState::absent(
                repository.clone(),
                state.clone(),
                RelativePath::new_from_initial_path("a").expect("the path"),
            );
            from.flags = from_flags;
            from.address.context = other.into();
            let delete = NodeChange {
                action: FileAction::Delete,
                flags: change::Flags::None,
                to: from.clone(),
                from,
            };

            stage_realized_delete(&repository, &state, &delete, true)
                .await
                .expect("the delete stages");

            let rows: Vec<(RepositoryId, NodeID)> = state
                .link_list(repository.clone())
                .await
                .expect("listing the links")
                .into_iter()
                .map(|row| (row.repository, row.local_node))
                .collect();
            assert_eq!(rows, [(linked, b)], "{from_flags:?}");
        }
    }))
    .await;
}

/// Relinking a move into a path below a link fails as an internal error and moves and stages
/// nothing in the tree searched: the lookup of the destination's directory crosses the link.
#[tokio::test]
async fn relinking_a_move_into_a_path_below_a_link_fails_and_stages_nothing() {
    Box::pin(with_execution(async {
        let (immutable, mutable, _execution) =
            test_store_create().await.expect("making test stores");
        let repository = in_memory::repository(immutable, mutable);
        let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
        let pin = in_memory::linked_revision_holding(&repository, linked_id, &["x.txt"]).await;
        let state = State::new();
        let link = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::link_node("lib", linked_id, pin),
            "lib",
        )
        .await;
        let other = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("other.txt"),
            "other.txt",
        )
        .await;
        let placed = async || {
            let mut placed = Vec::new();
            for node in [link, other] {
                let node = state
                    .node(repository.clone(), node)
                    .await
                    .expect("the node");
                placed.push((node.flags, node.parent));
            }
            placed
        };
        let placed_before = placed().await;
        let relative = |path: &str| RelativePath::new_from_initial_path(path).expect("the path");

        let refused = relink_moved_node(
            &state,
            &repository,
            &relative("other.txt"),
            other,
            &relative("lib/x.txt/moved.txt"),
            true,
        )
        .await
        .expect_err("the destination lies below the link");

        assert!(refused.is_internal(), "{refused:?}");
        assert_eq!(placed().await, placed_before);
    }))
    .await;
}

/// A realize, one of whose changes answers `Cancelled`, takes no change after it and reports
/// `Cancelled`.
#[tokio::test]
async fn a_realize_takes_no_change_after_one_answers_cancelled() {
    const FILES: usize = 50;
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-cancelled-change-");
        let repository = working_tree_repository(dir.path()).await;
        let target = State::new();
        let mut first = added(&repository, &target, "a.txt", file_node(b"first")).await;
        first.flags |= change::Flags::LocalMode;
        let mut changes = vec![first];
        changes.extend(stored_adds(&repository, &target, "b", FILES).await);
        let operation = TestFilesystemProvider::reading(dir.path())
            .with_cancelled_file_infos(&["a.txt"])
            .begin_operation()
            .await
            .expect("the operation begins");

        let realized = Box::pin(realize_changes(
            repository.clone(),
            operation,
            Arc::new(changes),
            &[],
            None,
            None,
            false,
            None,
            None,
            false,
            Arc::default(),
        ))
        .await;

        let written = files_below(dir.path().to_path_buf())
            .iter()
            .filter(|name| name.starts_with("b-"))
            .count();
        assert!(
            matches!(realized, Err(SyncError::Cancelled(_))) && written == 0,
            "{realized:?}, {written} of {FILES} files written"
        );
    }))
    .await;
}

/// A realize takes no change after a write it spawned answers `Cancelled` and reports `Cancelled`.
/// The write of a file stored as a fragment list, with the call cancelled, stops at its first leaf
/// and ends while the next change waits for its file information.
#[tokio::test]
async fn a_realize_takes_no_change_after_a_write_answers_cancelled() {
    const FILES: usize = 50;
    let call = lore_revision::runtime::Cancellation::new();
    let execution = crate::helper::cancellable_test_execution(call.clone());
    Box::pin(
        lore_base::runtime::LORE_CONTEXT.scope(execution, async move {
            let dir = lore_base::test_util::TempDir::new("lore-realize-cancelled-joined-write-");
            let repository = working_tree_repository(dir.path()).await;
            let target = State::new();
            let listed =
                stored_as_list(&repository, &pseudo_random_bytes(64 * 1024, 0), 4 * 1024).await;
            let mut waiting = added(&repository, &target, "b.txt", file_node(b"b")).await;
            waiting.flags |= change::Flags::LocalMode;
            let mut changes = vec![added(&repository, &target, "a.bin", listed).await, waiting];
            changes.extend(stored_adds(&repository, &target, "c", FILES).await);
            let write_answered = Arc::new(tokio::sync::Notify::new());
            let hook: PathHook = Arc::new(move |call, path| {
                if call == PathCall::Write && path.as_str() == "a.bin" {
                    write_answered.notify_one();
                }
                let waits = call == PathCall::FileInfo && path.as_str() == "b.txt";
                let write_answered = write_answered.clone();
                Box::pin(async move {
                    if waits {
                        write_answered.notified().await;
                    }
                })
            });
            let operation = TestFilesystemProvider::reading(dir.path())
                .with_path_hook(hook)
                .begin_operation()
                .await
                .expect("the operation begins");

            call.cancel();
            let realized = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                Box::pin(realize_changes(
                    repository.clone(),
                    operation,
                    Arc::new(changes),
                    &[],
                    None,
                    None,
                    false,
                    None,
                    None,
                    false,
                    Arc::default(),
                )),
            )
            .await
            .expect("the realize ends");

            let taken = files_below(dir.path().to_path_buf())
                .iter()
                .filter(|name| name.starts_with("c-"))
                .count();
            assert!(
                matches!(realized, Err(SyncError::Cancelled(_))) && taken == 0,
                "{realized:?}, {taken} of {FILES} files written"
            );
        }),
    )
    .await;
}

/// A realize whose call is cancelled while its last write is held, every change handed over,
/// removes no directory its deletes emptied and answers `Cancelled`: the delete of `a/b/x.txt`
/// empties `a/b`, which the view leaves out, and the cancel comes once discovery is complete and
/// the write of `c-00.txt` has answered.
#[tokio::test]
async fn a_realize_cancelled_in_its_last_write_removes_no_emptied_directory() {
    let call = lore_revision::runtime::Cancellation::new();
    let execution = crate::helper::cancellable_test_execution(call.clone());
    Box::pin(
        lore_base::runtime::LORE_CONTEXT.scope(execution, async move {
            let dir = lore_base::test_util::TempDir::new("lore-realize-cancelled-last-write-");
            let mut filter = Filter::default();
            filter.view.add_exclusion("/a/b/").unwrap();
            let repository = working_tree_repository_filtered(dir.path(), filter).await;
            let current = tree_holding(&repository, &["a/b/x.txt"], &[]).await;
            write_working_files(&repository, &[("a/b/x.txt", b"x")]).await;
            let mut changes = vec![delete_change(&repository, &current, "a/b/x.txt").await];
            changes.extend(stored_adds(&repository, &State::new(), "c", 1).await);
            let (release, released) = tokio::sync::watch::channel(false);
            let held = Arc::new(tokio::sync::Notify::new());
            let holding = held.clone();
            let hook: PathHook = Arc::new(move |call, path| {
                let holds = call == PathCall::Write && path.as_str() == "c-00.txt";
                if holds {
                    holding.notify_one();
                }
                let mut released = released.clone();
                Box::pin(async move {
                    if holds {
                        released
                            .wait_for(|released| *released)
                            .await
                            .expect("the release is kept");
                    }
                })
            });
            let provider = TestFilesystemProvider::reading(dir.path()).with_path_hook(hook);
            let removals = provider.empty_directory_removals.clone();
            let operation = provider
                .begin_operation()
                .await
                .expect("the operation begins");
            let stats = Arc::new(SyncRealizeStats::default());

            let cancelling = async {
                tokio::time::timeout(std::time::Duration::from_secs(60), async {
                    held.notified().await;
                    while !stats.discovery.complete.load(Ordering::Relaxed) {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the last write is held once discovery is complete");
                call.cancel();
                release.send_replace(true);
            };
            let (realized, ()) = tokio::join!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    Box::pin(realize_changes(
                        repository.clone(),
                        operation,
                        Arc::new(changes),
                        &[],
                        None,
                        None,
                        false,
                        None,
                        Some(&EmptiedDirectories::Target),
                        false,
                        stats.clone(),
                    )),
                ),
                cancelling,
            );
            let realized = realized.expect("the realize ends");

            let removed = removals.lock().clone();
            assert!(
                matches!(realized, Err(SyncError::Cancelled(_)))
                    && removed.is_empty()
                    && dir.path().join("a/b").is_dir()
                    && !dir.path().join("a/b/x.txt").exists(),
                "{realized:?}, removed {removed:?}"
            );
        }),
    )
    .await;
}

/// A delete of a directory deleted as a whole, whose call is cancelled once its walk has made its
/// last check and while its file deletes are held, answers `Cancelled` once they end and deletes
/// none of its directories: of `gone`, holding `a.txt` and `sub/b.txt`, it removes both files and
/// leaves `sub`.
#[tokio::test]
async fn a_whole_directory_delete_cancelled_while_its_files_drain_keeps_its_directories() {
    const ENTRIES: usize = 3;
    let call = lore_revision::runtime::Cancellation::new();
    let checks = lore_base::cancellation::test_util::start_sweep(&call, 0);
    let execution = crate::helper::cancellable_test_execution(call.clone());
    let dir = lore_base::test_util::TempDir::new("lore-subtree-delete-cancelled-drain-");
    let stats = Arc::new(SyncRealizeStats::default());
    let deleted = Box::pin(lore_base::runtime::LORE_CONTEXT.scope(execution, async {
        let repository = working_tree_repository(dir.path()).await;
        let current = tree_holding(&repository, &["gone/a.txt", "gone/sub/b.txt"], &[]).await;
        write_working_files(
            &repository,
            &[("gone/a.txt", b"a"), ("gone/sub/b.txt", b"b")],
        )
        .await;
        let (changes, subtrees) = state::diff_collect_subtrees(
            repository.clone(),
            current,
            repository.clone(),
            State::new(),
            lore_revision::state::diff::DiffFlags::empty(),
            FilterMode::Full,
        )
        .await
        .expect("the diff listing subtrees");
        assert!(
            changes.len() == 1 && changes[0].flags.is_subtree(),
            "{changes:?}"
        );
        let (walked, cancel) = (checks.clone(), call.clone());
        let hook: PathHook = Arc::new(move |call, path| {
            let holds = call == PathCall::Remove && path.as_str().ends_with(".txt");
            let (walked, cancel) = (walked.clone(), cancel.clone());
            Box::pin(async move {
                if holds {
                    tokio::time::timeout(std::time::Duration::from_secs(60), async {
                        while walk_checks(&walked) <= ENTRIES {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("the walk ends while its file deletes are held");
                    cancel.cancel();
                }
            })
        });
        let context = Arc::new(DeleteContext {
            repository: repository.clone(),
            operation: TestFilesystemProvider::reading(dir.path())
                .with_path_hook(hook)
                .begin_operation()
                .await
                .expect("the operation begins"),
            state_stage: None,
            dry_run: false,
            merge_current: None,
            stats: stats.clone(),
            cancellation: lore_revision::runtime::CancellationCheck::current(),
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            realize_subtree_delete(&context, &changes[0], &subtrees, &changes, &[]),
        )
        .await
        .expect("the delete ends")
    }))
    .await;
    lore_base::cancellation::test_util::end_sweep(&checks);

    let walked = stats.complete.file_delete_total.load(Ordering::Relaxed);
    assert!(
        matches!(deleted, Err(SyncError::Cancelled(_)))
            && walked == ENTRIES
            && dir.child("gone/sub").is_dir()
            && !dir.child("gone/a.txt").exists()
            && !dir.child("gone/sub/b.txt").exists(),
        "{deleted:?}, {walked} entries walked, left {:?}",
        files_below(dir.path().to_path_buf())
    );
}

/// How many of the checks `sweep` counted were made in `fs/realize.rs`: while a whole-directory
/// delete walks, those of its walk, one before each entry and one after the last.
fn walk_checks(sweep: &lore_base::cancellation::test_util::Sweep) -> usize {
    sweep
        .sites()
        .iter()
        .filter(|site| site.file().replace('\\', "/").ends_with("fs/realize.rs"))
        .count()
}

/// The changes adding `count` files named `{prefix}-{index:02}.txt` below the root of `target`,
/// which it adds them to, with their content stored.
async fn stored_adds(
    repository: &Arc<RepositoryContext>,
    target: &Arc<State>,
    prefix: &str,
    count: usize,
) -> Vec<NodeChange> {
    let mut changes = Vec::with_capacity(count);
    for index in 0..count {
        let content = format!("file {index}");
        store_fragment(
            repository,
            content.as_bytes(),
            FragmentFlags::empty(),
            content.len() as u64,
        )
        .await;
        let name = format!("{prefix}-{index:02}.txt");
        changes.push(added(repository, target, &name, file_node(content.as_bytes())).await);
    }
    changes
}

/// The change adding `node` at `name` below the root of `target`, which it adds `node` to.
async fn added(
    repository: &Arc<RepositoryContext>,
    target: &Arc<State>,
    name: &str,
    node: Node,
) -> NodeChange {
    let path = relative(name);
    let id = target
        .node_add(repository.clone(), ROOT_NODE, node, name)
        .await
        .expect("the node adds");
    let to = NodeChangeState::of(
        NodeMapping {
            repository: repository.clone(),
            state: target.clone(),
            path: path.clone(),
            node: id,
        },
        &node,
    );
    NodeChange {
        action: FileAction::Add,
        flags: change::Flags::None,
        from: to.invalid(path),
        to,
    }
}

/// A check of a directory a sync deletes, whose comparison of a file in it with the content a move
/// carries out of it fails, answers the failure only once the walk of the directory has ended. The
/// walk is still handing over changes when the comparison fails.
#[tokio::test]
async fn a_failed_check_of_a_deleted_directory_ends_its_walk_before_it_answers() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-deleted-walk-");
        let repository = working_tree_repository(dir.path()).await;
        let stored = async |content: &[u8]| {
            store_fragment(
                &repository,
                content,
                FragmentFlags::empty(),
                content.len() as u64,
            )
            .await;
            file_node(content)
        };

        let current = State::new();
        let gone = add_clean(
            &repository,
            &current,
            ROOT_NODE,
            (committed_directory, "gone"),
        )
        .await;
        let held = stored(b"aa").await;
        let held_id = current
            .node_add(repository.clone(), gone, held, "a.txt")
            .await
            .expect("the node adds");
        let target = State::new();
        let kept = add_clean(
            &repository,
            &target,
            ROOT_NODE,
            (committed_directory, "kept"),
        )
        .await;
        let moved = stored(b"cccc").await;
        let moved_id = target
            .node_add(repository.clone(), kept, moved, "a.txt")
            .await
            .expect("the node adds");

        let held_at = |state: &Arc<State>, path: &str, node: NodeID, at: &Node| {
            NodeChangeState::of(
                NodeMapping {
                    repository: repository.clone(),
                    state: state.clone(),
                    path: relative(path),
                    node,
                },
                at,
            )
        };
        let measured = |path: &str| NodeChangeState {
            observed: Some(lore_revision::fs::filesystem_provider::FileInfo::File {
                executable: None,
                size: 4,
                mtime: 1,
            }),
            flags: NodeFlags::File,
            ..NodeChangeState::absent(repository.clone(), current.clone(), relative(path))
        };
        let delete = delete_of(&repository, &current, "gone", gone).await;
        let carried = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: held_at(&current, "gone/a.txt", held_id, &held),
            to: held_at(&target, "kept/a.txt", moved_id, &moved),
        };
        let incoming = IncomingChanges::new(Arc::new(vec![delete.clone(), carried]));
        let modified = NodeChange {
            action: FileAction::Keep,
            flags: change::Flags::Modify,
            from: held_at(&current, "gone/a.txt", held_id, &held),
            to: measured("gone/a.txt"),
        };
        let untracked = NodeChange {
            action: FileAction::Add,
            flags: change::Flags::None,
            from: NodeChangeState::absent(
                repository.clone(),
                current.clone(),
                relative("gone/b.txt"),
            ),
            to: measured("gone/b.txt"),
        };

        let walking = Arc::new(());
        let walk_holds = walking.clone();
        let walk =
            state::ChangeStream::<state::FilesystemDiffStats>::spawn(move |changes| async move {
                let _walking = walk_holds;
                state::stream::emit(&changes, || modified).await?;
                for _ in 0..2000 {
                    state::stream::emit(&changes, || untracked.clone()).await?;
                }
                Ok(state::FilesystemDiffStats::default())
            });
        let operation = TestFilesystemProvider::reading(dir.path())
            .with_failing_comparisons(&["gone/a.txt"])
            .begin_operation()
            .await
            .expect("the operation begins");

        let refused = refuse_local_work_below(
            &operation,
            &delete,
            walk,
            &lore_revision::revision::sync::SyncVerifyStats::default(),
            &incoming,
        )
        .await;

        assert!(
            refused.as_ref().is_err_and(SyncError::is_internal) && Arc::strong_count(&walking) == 1,
            "{refused:?}, the walk still running: {}",
            Arc::strong_count(&walking) > 1
        );
    }))
    .await;
}

/// A realize answers its consumer's failure before its producer's, which fails with an internal
/// error once the consumer has stopped and closed the channel between them.
#[test]
fn a_realize_answers_its_consumers_failure_before_its_producers() {
    let realized = modify_add_result(
        Ok(Err(SyncError::internal("Recursion task failed"))),
        Ok(Err(lore_base::error::Cancelled.into())),
    );
    assert!(
        matches!(realized, Err(SyncError::Cancelled(_))),
        "{realized:?}"
    );
}

/// The check of a deleted directory holds its references once, beside the walk it reads, the
/// entry it checks and the check of that entry it awaits.
#[tokio::test]
async fn a_deleted_directory_check_holds_its_references_once() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-deleted-check-size-");
        let repository = working_tree_repository(dir.path()).await;
        let current = State::new();
        let gone = add_clean(
            &repository,
            &current,
            ROOT_NODE,
            (committed_directory, "gone"),
        )
        .await;
        let delete = delete_of(&repository, &current, "gone", gone).await;
        let entry = NodeChange {
            action: FileAction::Add,
            flags: change::Flags::None,
            from: NodeChangeState::absent(
                repository.clone(),
                current.clone(),
                relative("gone/a.txt"),
            ),
            to: NodeChangeState::absent(
                repository.clone(),
                current.clone(),
                relative("gone/a.txt"),
            ),
        };
        let incoming = IncomingChanges::new(Arc::new(vec![delete.clone()]));
        let stats = lore_revision::revision::sync::SyncVerifyStats::default();
        let operation = TestFilesystemProvider::new()
            .begin_operation()
            .await
            .expect("the operation begins");
        let walk = state::ChangeStream::<state::FilesystemDiffStats>::spawn(|_| async {
            Ok(state::FilesystemDiffStats::default())
        });
        let check = size_of_val(&holds_local_work(&operation, &entry, Some(&incoming)));
        let walked = size_of_val(&walk);

        let refuse = refuse_local_work_below(&operation, &delete, walk, &stats, &incoming);

        assert!(
            size_of_val(&refuse)
                <= check + size_of::<NodeChange>() + walked + 6 * size_of::<usize>(),
            "the check holds {} bytes beside a check of an entry of {}, an entry of {} and a walk \
             of {}",
            size_of_val(&refuse),
            check,
            size_of::<NodeChange>(),
            walked
        );
    }))
    .await;
}

/// The base side of a conflict ([`base_side`]), the merged branch's change first: that change's own
/// `from`; where the join put it onto the current branch's node, the current branch's `from` of the
/// same file; and none where the current branch's side holds another file, where neither holds a
/// file ID, or where the base side holds no node.
#[tokio::test]
async fn a_conflict_takes_its_base_from_the_side_that_holds_the_same_file() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-base-side-");
        let repository = working_tree_repository(dir.path()).await;
        let edit = |node: NodeID, file: lore_base::types::Context, flags: change::Flags| {
            let mut edit = add_of(&repository, "Dir/a.txt", node);
            edit.action = FileAction::Keep;
            edit.flags = flags;
            edit.to.address.context = file;
            edit.from = edit.to.clone();
            edit
        };
        let file = lore_base::types::Context::from(uuid::Uuid::now_v7());
        let other = lore_base::types::Context::from(uuid::Uuid::now_v7());
        let none = lore_base::types::Context::default();
        let theirs = edit(5, file, change::Flags::None);
        let mine = edit(6, file, change::Flags::None);
        let on_mine = edit(6, file, change::Flags::FromTarget);
        let mut no_node = theirs.clone();
        no_node.from.mapping.node = INVALID_NODE;

        assert!(
            base_side(&theirs, &mine).is_some_and(|base| std::ptr::eq(base, &theirs.from)),
            "the merged branch's own base"
        );
        assert!(
            base_side(&on_mine, &mine).is_some_and(|base| std::ptr::eq(base, &mine.from)),
            "the current branch's base of the same file"
        );
        assert!(
            base_side(&on_mine, &edit(7, other, change::Flags::None)).is_none(),
            "another file"
        );
        assert!(
            base_side(
                &edit(6, none, change::Flags::FromTarget),
                &edit(7, none, change::Flags::None)
            )
            .is_none(),
            "no file ID"
        );
        assert!(base_side(&no_node, &mine).is_none(), "no node");
    }))
    .await;
}

/// A local edit that preserves file size and recorded modification time must still be detected by
/// content hash before sync replaces or deletes the file.
#[tokio::test]
async fn verify_refuses_replace_and_delete_when_size_and_mtime_match_but_content_differs() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let path = relative("s.txt");
        let realized = b"x\n";
        let edited = b"y\n";
        let incoming = b"zz\n";

        write_working_file(&repository, &path, edited).await;
        record_time(&repository, &path).await;

        let current = state_holding(&repository, &path, file_node(realized), 1).await;
        let target = state_holding(&repository, &path, file_node(incoming), 2).await;

        let replace = Box::pin(verify_action(
            &repository,
            &path,
            &current,
            &target,
            &current,
            FileAction::Keep,
        ))
        .await;
        assert!(
            is_local_modifications(&replace),
            "replacing a file edited with preserved size and mtime must fail, got {replace:?}"
        );

        let delete = Box::pin(verify_action(
            &repository,
            &path,
            &current,
            &target,
            &current,
            FileAction::Delete,
        ))
        .await;
        assert!(
            is_local_modifications(&delete),
            "deleting a file edited with preserved size and mtime must fail, got {delete:?}"
        );

        write_working_file(&repository, &path, realized).await;
        record_time(&repository, &path).await;

        let unmodified = Box::pin(verify_action(
            &repository,
            &path,
            &current,
            &target,
            &current,
            FileAction::Keep,
        ))
        .await
        .expect("an unmodified file must be allowed to realize");
        assert_eq!(unmodified.0, Verdict::Realize);
    }))
    .await;
}

/// A local edit at a move source that preserves file size and recorded modification time must
/// still be detected by content hash and refuse the move.
#[tokio::test]
async fn verify_refuses_move_when_size_and_mtime_match_but_content_differs() {
    Box::pin(with_execution(async {
        let dir = lore_base::test_util::TempDir::new("lore-realize-test-");
        let repository = working_tree_repository(dir.path()).await;
        let from = relative("from.txt");
        let to = relative("to.txt");
        let realized = b"x\n";
        let edited = b"y\n";
        let incoming = b"zz\n";

        write_working_file(&repository, &from, edited).await;
        record_time(&repository, &from).await;

        let start = state_holding(&repository, &from, file_node(realized), 1).await;
        let target = state_holding(&repository, &to, file_node(incoming), 2).await;
        let operation = repository
            .file_system()
            .begin_operation()
            .await
            .expect("filesystem operation");
        let mut change = NodeChange {
            action: FileAction::Move,
            flags: change::Flags::None,
            from: side(&repository, &start, from),
            to: side(&repository, &target, to),
        };
        let verified = Box::pin(verify_filesystem(
            &mut change,
            repository.clone(),
            operation.read_operation().clone(),
            NodeMapping::root(repository.clone(), start.state.clone()),
            false,
            false,
            false,
            Arc::default(),
            FilterMode::Full,
            &IncomingChanges::new(Arc::default()),
        ))
        .await;
        assert!(
            is_local_modifications(&verified),
            "moving a file edited with preserved size and mtime must fail, got {verified:?}"
        );
    }))
    .await;
}
