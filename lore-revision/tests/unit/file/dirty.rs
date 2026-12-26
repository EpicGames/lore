// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixtures build working-tree state directly; what these test is how the walk reads it.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::Ordering;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::file::dirty::*;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterStates;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::StateNodeChildrenIterator;
use lore_revision::state::step_counting;
use lore_revision::util::path::RelativePath;
use lore_revision::util::path::RelativePathBuf;
use lore_storage::hash::hash_string;

use crate::dirty_move_fixture::children_named;
use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::dirtied;
use crate::dirty_move_fixture::dirty_moved;
use crate::dirty_move_fixture::folded_children;
use crate::dirty_move_fixture::holds as fixture_holds;
use crate::dirty_move_fixture::linked_node;
use crate::dirty_move_fixture::made_directory;
use crate::dirty_move_fixture::node_at;
use crate::dirty_move_fixture::node_id_at;
use crate::dirty_move_fixture::removed;
use crate::dirty_move_fixture::removed_directory;
use crate::dirty_move_fixture::restaged;
use crate::dirty_move_fixture::stage_path;
use crate::dirty_move_fixture::staged;
use crate::dirty_move_fixture::staged_moved;
use crate::dirty_move_fixture::statused;
use crate::dirty_move_fixture::tree_paths;
use crate::dirty_move_fixture::with_instance;
use crate::dirty_move_fixture::written;
use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::TestRepository;
use crate::helper::default_repository_creation_args;
use crate::helper::mount_intermediate_at;
use crate::helper::next_tree;
use crate::helper::store_as_staged;
use crate::helper::test_commit;
use crate::helper::test_file_write;

/// Every path a call names is read through the one operation it opens, whatever the call
/// finds: a provider that freezes hands out one snapshot, and a walk opening a second
/// operation would measure one path against a tree the others never saw.
///
/// The test provider holds none of the paths, so each costs the one lookup that settles it
/// and the walk reaches no listing.
#[tokio::test]
async fn one_call_reads_the_working_tree_through_one_operation() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    let repository = Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem.clone()),
    ));
    let paths: Vec<RelativePath> = ["one.txt", "two.txt", "three.txt"]
        .into_iter()
        .map(|name| RelativePathBuf::new().push_and_freeze(name))
        .collect();

    LORE_CONTEXT
        .scope(execution, async move {
            let state = State::new();
            dirty_relative_paths_in(repository, state.clone(), state, paths)
                .await
                .expect("marking the named paths");
        })
        .await;

    assert_eq!(
        1,
        filesystem.begins(),
        "The call opened an operation per path rather than one for the whole of it"
    );
    assert_eq!(
        3,
        filesystem.file_infos(),
        "The paths were not all read through the operation"
    );
    assert_eq!(vec![false], *filesystem.finalize_events.lock());
}

/// A named path below a directory the ignore file leaves out whole is left out whatever it
/// holds, so the call reads nothing of the working tree for it.
#[tokio::test]
async fn a_path_below_an_ignored_directory_is_left_out_unread() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    let repository = Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem.clone())
            .with_filter(Arc::new(crate::helper::test_filter(&["ignored/"], &[]))),
    ));
    let paths: Vec<RelativePath> = ["ignored/a.txt", "ignored/b.txt"]
        .into_iter()
        .map(crate::helper::relative_path)
        .collect();

    LORE_CONTEXT
        .scope(execution, async move {
            let state = State::new();
            dirty_relative_paths_in(repository, state.clone(), state, paths)
                .await
                .expect("marking the named paths");
        })
        .await;

    assert_eq!(
        0,
        filesystem.file_infos(),
        "The call read the working tree for paths the filter leaves out whatever they hold"
    );
}

/// A layer's trees hold below its source what the filter names below its mount, so a path the
/// layer tracks is looked up at the source spelling. Below the parent's ignored `lay/sub/`, which
/// leaves out whatever a path below it holds, the tracked `debug.log` is still read from the
/// working tree, while an untracked `new.log` beside it is left out unread.
///
/// Looking the mount spelling up in the layer's trees would find nothing, and leave out the
/// tracked file with the untracked one.
#[tokio::test]
async fn a_tracked_layer_path_the_ignore_file_names_is_looked_up_below_the_source() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    let mut filter = Filter::default();
    filter
        .ignore
        .add_exclusion("/lay/sub/")
        .expect("ignore rule");
    let repository = Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem.clone())
            .with_filter(Arc::new(filter)),
    ));

    LORE_CONTEXT
        .scope(execution, async move {
            // The layer's tree holds `src/sub/debug.log`; the layer is mounted at `lay/`.
            let state = State::new();
            let mut parent = ROOT_NODE;
            for name in ["src", "sub"] {
                let directory = Node {
                    name_hash: lore_storage::hash::hash_string(name),
                    ..Default::default()
                };
                parent = state
                    .node_add(repository.clone(), parent, directory, name)
                    .await
                    .expect("adding a source directory");
            }
            let tracked = Node {
                flags: NodeFlags::File.bits(),
                name_hash: lore_storage::hash::hash_string("debug.log"),
                ..Default::default()
            };
            state
                .node_add(repository.clone(), parent, tracked, "debug.log")
                .await
                .expect("tracking the file");

            let walk = DirtyWalk::new(
                repository
                    .file_system()
                    .begin_operation()
                    .await
                    .expect("beginning an operation")
                    .read_operation()
                    .clone(),
                repository.clone(),
                state.clone(),
                state,
                Arc::new(DirtyStats::default()),
                None,
            )
            .await
            .expect("reading the link registry");
            let walk = CheckedWalk::new(walk, FileCheck::MarkEvery);

            let root = DirtyNodes {
                current: ROOT_NODE,
                staged: ROOT_NODE,
            };
            let reads = async |mount: &str, source: &str| {
                let before = filesystem.file_infos();
                dirty_named_path(
                    &walk,
                    root,
                    &crate::helper::relative_path(source),
                    &crate::helper::relative_path(mount),
                )
                .await
                .expect("marking the path");
                filesystem.file_infos() - before
            };

            assert_ne!(
                0,
                reads("lay/sub/debug.log", "src/sub/debug.log").await,
                "The tracked layer file was left out by the parent's ignore rule"
            );
            assert_eq!(
                0,
                reads("lay/sub/new.log", "src/sub/new.log").await,
                "An untracked file beside it was read past the ignore rule"
            );
            assert_eq!(
                0,
                reads("lay/sub/debug.log", "lay/sub/debug.log").await,
                "The mount spelling was looked up in the layer's trees"
            );
        })
        .await;
}

/// The repository tracks no links, so a listing yields none and the walk marks none: a link
/// beside a file leaves the file marked and nothing standing for the link.
///
/// The listing is what the walk reads a directory through, so one reaching the filesystem
/// directly instead would mark the link as the file it resolves to.
#[cfg(unix)]
#[tokio::test]
async fn a_link_beside_a_file_is_left_unmarked() {
    let dir = lore_base::test_util::TempDir::new("lore-dirty-test-");
    std::fs::write(dir.path().join("file.txt"), b"content").expect("write file");
    std::os::unix::fs::symlink(dir.path().join("file.txt"), dir.path().join("link.txt"))
        .expect("create link");
    let (repository, execution) = working_tree_repository(dir.path()).await;

    LORE_CONTEXT
        .scope(execution, async move {
            let state = State::new();
            let stats = walk_root(&repository, &state).await;

            assert_eq!(
                1,
                stats.add_count.load(Ordering::Relaxed),
                "The walk marked something beyond the one file the repository tracks"
            );
            assert!(
                holds(&state, &repository, "file.txt").await,
                "The file the repository tracks was not marked"
            );
            assert!(
                !holds(&state, &repository, "link.txt").await,
                "The link was marked, which the repository tracks nothing for"
            );
        })
        .await;
}

/// A link standing where a tracked file was is a path the repository holds nothing at, so the
/// node is marked deleted: the listing names what the working tree holds and it names no link.
///
/// Presence read from the filesystem per child instead would stat through the link, report the
/// target it resolves to, and leave the node neither deleted nor modified.
#[cfg(unix)]
#[tokio::test]
async fn a_tracked_file_a_link_now_stands_at_is_deleted() {
    let dir = lore_base::test_util::TempDir::new("lore-dirty-test-");
    std::fs::write(dir.path().join("target.txt"), b"content").expect("write file");
    std::os::unix::fs::symlink(dir.path().join("target.txt"), dir.path().join("file.txt"))
        .expect("create link");
    let (repository, execution) = working_tree_repository(dir.path()).await;

    LORE_CONTEXT
        .scope(execution, async move {
            let state = State::new();
            let tracked = Node {
                flags: NodeFlags::File.bits(),
                name_hash: lore_storage::hash::hash_string("file.txt"),
                ..Default::default()
            };
            state
                .node_add(repository.clone(), ROOT_NODE, tracked, "file.txt")
                .await
                .expect("tracking the file");

            let stats = walk_root(&repository, &state).await;

            assert_eq!(
                1,
                stats.delete_count.load(Ordering::Relaxed),
                "The tracked file a link now stands at was not marked deleted"
            );
        })
        .await;
}

/// A path the operation cannot describe is not one that is gone: marking it as deleted would
/// stage the removal of a file that is there, so the walk reports the failure instead.
#[tokio::test]
async fn a_path_the_operation_cannot_describe_fails_the_walk() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_file_info());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    let repository = Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem),
    ));
    let paths = vec![RelativePathBuf::new().push_and_freeze("tracked.txt")];

    let result = LORE_CONTEXT
        .scope(execution, async move {
            let state = State::new();
            dirty_relative_paths_in(repository, state.clone(), state, paths).await
        })
        .await;

    assert!(
        result.is_err(),
        "the walk treated a path it could not describe as absent"
    );
}

/// Marking dirty the paths below a committed file the working tree holds as a directory, a file and
/// a directory below a missing name and below the file itself, marks the file deleted and adds one
/// directory beside it, which holds them marked added, adding nothing below the file, and marks a
/// path beside them.
#[tokio::test]
async fn paths_below_a_committed_file_mark_one_directory_beside_it() {
    with_instance(|instance| async move {
        let first = committed(&instance, &["f.txt", "other.txt"]).await;
        let file = first
            .find_node_link(instance.repository.clone(), "f.txt")
            .await
            .expect("the file")
            .node;
        std::fs::remove_file(instance.path.join("f.txt")).expect("the delete on disk");
        written(&instance, &["f.txt/sub/new.txt", "f.txt/new.txt"]);
        std::fs::write(instance.path.join("other.txt"), b"edited").expect("the edit on disk");
        let paths = [
            "f.txt/sub/new.txt",
            "f.txt/new.txt",
            "f.txt/sub",
            "other.txt",
        ]
        .into_iter()
        .map(|path| LoreString::from(&instance.path.join(path)))
        .collect();

        let signature = dirty(instance.repository.clone(), LoreArray::from_vec(paths))
            .await
            .expect("the paths beside the file are marked");
        let staged = State::deserialize(instance.repository.clone(), signature)
            .await
            .expect("the staged tree");
        let below = staged
            .node(instance.repository.clone(), file)
            .await
            .expect("the file's record")
            .child;
        assert_eq!(
            below,
            first
                .node(instance.repository.clone(), file)
                .await
                .expect("the committed file")
                .child,
            "a node was added below the file"
        );
        let other = staged
            .find_node_link(instance.repository.clone(), "other.txt")
            .await
            .expect("other.txt")
            .node;
        let marked = staged
            .node(instance.repository.clone(), other)
            .await
            .expect("other.txt's record");
        assert!(marked.is_dirty(), "flags {:#x}", marked.flags);
        let replaced = staged
            .node(instance.repository.clone(), file)
            .await
            .expect("the file's record");
        assert!(replaced.is_dirty_delete(), "flags {:#x}", replaced.flags);
        assert_eq!(
            children_named(&instance, &staged, ROOT_NODE, "f.txt").await,
            2,
            "the nodes named f.txt"
        );
        for path in ["f.txt", "f.txt/sub", "f.txt/sub/new.txt", "f.txt/new.txt"] {
            let node = node_at(&instance, &staged, path).await;
            assert!(node.is_dirty_add(), "{path}'s flags {:#x}", node.flags);
        }
    })
    .await;
}

/// A directory marked dirty as added keeps its mark once the file added in it is removed and its
/// path marked dirty or staged again: the working tree still holds the directory, and a node the
/// staged tree holds unmarked a commit would store unhashed.
#[tokio::test]
async fn an_added_directory_keeps_its_mark_once_the_added_file_it_held_leaves() {
    for staging in [false, true] {
        with_instance(|instance| async move {
            committed(&instance, &["other.txt"]).await;
            std::fs::create_dir(instance.path.join("new")).expect("mkdir");
            written(&instance, &["new/file.txt", "added.txt"]);
            for path in ["new", "new/file.txt", "added.txt"] {
                dirty(
                    instance.repository.clone(),
                    LoreArray::from_vec(vec![LoreString::from(&instance.path.join(path))]),
                )
                .await
                .expect("the add marked");
            }
            std::fs::remove_file(instance.path.join("new/file.txt")).expect("the delete on disk");
            let gone =
                LoreArray::from_vec(vec![LoreString::from(&instance.path.join("new/file.txt"))]);
            if staging {
                lore_revision::file::stage::stage(
                    instance.repository.clone(),
                    &instance.write_token,
                    gone,
                    lore_revision::stage::StageOptions {
                        scan: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("the stage");
            } else {
                dirty(instance.repository.clone(), gone)
                    .await
                    .expect("the reverted add marked");
            }

            let (_, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
                .await
                .expect("the states");
            let staged = staged.expect("a staged tree");
            let directory = staged
                .find_node_link(instance.repository.clone(), "new")
                .await
                .expect("the directory")
                .node;
            let directory = staged
                .node(instance.repository.clone(), directory)
                .await
                .expect("its record");
            assert!(
                directory.is_dirty_add() && !directory.is_staged() && directory.child().is_none(),
                "staging {staging}: flags {:#x}",
                directory.flags
            );
            let added = staged
                .find_node_link(instance.repository.clone(), "added.txt")
                .await
                .expect("the file added beside it")
                .node;
            let added = staged
                .node(instance.repository.clone(), added)
                .await
                .expect("its record");
            assert!(
                added.is_dirty_add(),
                "staging {staging}: flags {:#x}",
                added.flags
            );
        })
        .await;
    }
}

/// Marking dirty an edited file in a directory `lore dirty move` renamed marks it modified as well
/// as moved.
#[tokio::test]
async fn marking_an_edited_file_in_a_dirty_moved_directory_dirty_marks_it_moved_and_modified() {
    with_instance(|instance| async move {
        committed(&instance, &["d/a.txt", "d/b.txt"]).await;
        dirty_moved(&instance, "d", "e").await;
        std::fs::write(instance.path.join("e/b.txt"), b"edited in place").expect("the edit");
        let staged = dirtied(&instance, "e/b.txt").await;
        let edited = node_at(&instance, &staged, "e/b.txt").await;
        assert!(
            edited.is_dirty_move() && edited.is_dirty_modify() && !edited.is_staged(),
            "e/b.txt: flags {:#x}",
            edited.flags
        );
        let untouched = node_at(&instance, &staged, "e/a.txt").await;
        assert!(
            untouched.is_dirty_move() && !untouched.is_dirty_modify(),
            "e/a.txt: flags {:#x}",
            untouched.flags
        );
    })
    .await;
}

/// Marking a directory dirty keeps the moves `lore dirty move` marked out of it, to another
/// directory and to another name in it: the working tree lacks their committed names, and the
/// staged tree holds them elsewhere.
#[tokio::test]
async fn marking_a_directory_dirty_keeps_the_moves_out_of_it() {
    with_instance(|instance| async move {
        committed(&instance, &["d/x", "d/y"]).await;
        dirty_moved(&instance, "d/x", "e").await;
        dirty_moved(&instance, "d/y", "d/z").await;
        let staged = dirtied(&instance, "d").await;
        for path in ["e", "d/z"] {
            let node = node_at(&instance, &staged, path).await;
            assert!(node.is_dirty_move(), "{path}: flags {:#x}", node.flags);
        }
    })
    .await;
}

/// Marking dirty the removal of a file in a directory `lore dirty move` moved marks it deleted at
/// its moved path, which the current revision holds at its committed one.
#[tokio::test]
async fn marking_a_removed_file_in_a_dirty_moved_directory_dirty_marks_it_deleted() {
    with_instance(|instance| async move {
        committed(&instance, &["d/f.txt", "d/g.txt"]).await;
        dirty_moved(&instance, "d", "e").await;
        std::fs::remove_file(instance.path.join("e/f.txt")).expect("the delete on disk");
        let staged = dirtied(&instance, "e/f.txt").await;
        let removed = node_at(&instance, &staged, "e/f.txt").await;
        assert!(
            removed.is_dirty_delete() && !removed.is_staged(),
            "e/f.txt: flags {:#x}",
            removed.flags
        );
    })
    .await;
}

/// Marking dirty a file written again at the path of a file staged for deletion keeps the staged
/// deletion and marks the new file added beside it, so the commit deletes the committed file and
/// the staged tree holds the new one marked added past it.
#[tokio::test]
async fn marking_a_file_staged_for_deletion_dirty_keeps_its_staged_deletion() {
    with_instance(|instance| async move {
        let first = committed(&instance, &["f.txt", "other.txt"]).await;
        let f = first
            .find_node_link(instance.repository.clone(), "f.txt")
            .await
            .expect("the committed file")
            .node;
        std::fs::remove_file(instance.path.join("f.txt")).expect("the delete on disk");
        stage_path(&instance, "f.txt").await;
        std::fs::write(instance.path.join("f.txt"), b"written again").expect("the write");
        let staged = dirtied(&instance, "f.txt").await;
        let deleted = staged
            .node(instance.repository.clone(), f)
            .await
            .expect("the deleted file");
        assert!(
            deleted.is_staged_delete(),
            "f.txt: flags {:#x}",
            deleted.flags
        );

        let revision = test_commit(&instance, "Deleted").await;
        let held = tree_paths(&instance, &revision).await;
        assert!(
            !held.contains_key("f.txt"),
            "the revision holds {:?}",
            held.keys()
        );
        let staged = dirtied(&instance, "other.txt").await;
        let added = node_at(&instance, &staged, "f.txt").await;
        assert!(
            added.is_dirty_add() && !added.is_staged(),
            "f.txt: flags {:#x}",
            added.flags
        );
    })
    .await;
}

/// A repository rooted at `path`, with the stores and execution context a walk needs.
#[cfg(unix)]
async fn working_tree_repository(
    path: &std::path::Path,
) -> (
    Arc<RepositoryContext>,
    Arc<lore_revision::interface::ExecutionContext>,
) {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    (
        Arc::new(RepositoryContext::new(
            default_repository_creation_args(immutable_store, mutable_store).with_path(path),
        )),
        execution,
    )
}

/// Marks the repository's root against `state` on both sides, answering with what the walk
/// counted. One state for both is a working copy with nothing staged, which shares the
/// current tree's storage.
#[cfg(unix)]
async fn walk_root(repository: &Arc<RepositoryContext>, state: &Arc<State>) -> Arc<DirtyStats> {
    let walk = DirtyWalk::new(
        repository
            .file_system()
            .begin_operation()
            .await
            .expect("beginning an operation")
            .read_operation()
            .clone(),
        repository.clone(),
        state.clone(),
        state.clone(),
        Arc::new(DirtyStats::default()),
        None,
    )
    .await
    .expect("reading the link registry");
    let walk = CheckedWalk::new(walk, FileCheck::MarkEvery);
    let root = DirtyNodes {
        current: ROOT_NODE,
        staged: ROOT_NODE,
    };

    dirty_directory(
        &walk,
        root,
        StagedParent {
            base: ROOT_NODE,
            names: None,
        },
        &RelativePath::new(),
        (FilterStates::ROOT, false),
    )
    .await
    .expect("marking the working tree");

    walk.stats.clone()
}

/// Whether `state` holds a node at `path`.
#[cfg(unix)]
async fn holds(state: &Arc<State>, repository: &Arc<RepositoryContext>, path: &str) -> bool {
    state
        .find_node_link(repository.clone(), path)
        .await
        .is_ok_and(|link| link.is_valid())
}

/// The chain steps the calling thread's finds and children walks have taken.
fn steps_on_this_thread() -> u64 {
    step_counting::set_chain_step_counting(true);
    step_counting::thread_chain_steps() + step_counting::thread_walk_steps()
}

/// Marks `path` below `instance` dirty, answering with the staged revision and the chain steps
/// the call took on this thread.
async fn dirtied_counting(instance: &TestRepository, path: &str) -> (Hash, u64) {
    let before = steps_on_this_thread();
    let signature = dirty(
        instance.repository.clone(),
        LoreArray::from_vec(vec![LoreString::from(&instance.path.join(path))]),
    )
    .await
    .expect("the dirty marks");
    (signature, steps_on_this_thread() - before)
}

/// `count` file paths in `dir`.
fn files_in(dir: &str, count: usize) -> Vec<String> {
    (0..count).map(|index| format!("{dir}/f{index}")).collect()
}

/// How many children of the directory at `path` in the staged revision `signature` `marked` holds
/// for.
async fn children_marked(
    instance: &TestRepository,
    signature: Hash,
    path: &str,
    marked: impl Fn(&Node) -> bool,
) -> usize {
    let staged = State::deserialize(instance.repository.clone(), signature)
        .await
        .expect("the staged state");
    let dir = node_id_at(instance, &staged, path).await;
    let children = staged
        .node_children(instance.repository.clone(), dir)
        .await
        .expect("the directory's children");
    let mut count = 0;
    for child in children {
        let node = staged
            .node(instance.repository.clone(), child)
            .await
            .expect("the child's record");
        count += usize::from(marked(&node));
    }
    count
}

/// Marking a wide directory dirty resolves each entry of the working tree's listing from one
/// listing of the directory in each tree, and each child the working tree lacks from those too:
/// its new files, with nothing staged, where the trees share one State; then its unchanged files
/// and its deleted files, with a staged tree of its own. Each costs the walk a few steps per child
/// at most, where a search of the chain for each name costs N(N-1)/2 steps for N, and marks each
/// child. The deleted files cost a step each in each tree's listing and none more: the children
/// the working tree lacks come from the current tree's listing.
#[tokio::test]
async fn dirtying_a_wide_directory_steps_through_each_child_a_few_times_at_most() {
    with_instance(|instance| async move {
        const N: usize = 256;
        let kept = files_in("kept", N);
        let committing: Vec<&str> = ["new/seed"]
            .into_iter()
            .chain(kept.iter().map(String::as_str))
            .collect();
        committed(&instance, &committing).await;
        let added = files_in("new", N);
        written(
            &instance,
            &added.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let (signature, steps) = dirtied_counting(&instance, "new").await;
        assert!(steps < 4 * N as u64, "the new files took {steps} steps");
        let adds = children_marked(&instance, signature, "new", Node::is_dirty_add).await;
        assert_eq!(adds, N, "the new files are marked added");
        let (signature, steps) = dirtied_counting(&instance, "kept").await;
        assert!(
            steps < 4 * N as u64,
            "the unchanged files took {steps} steps"
        );
        let modifies = children_marked(&instance, signature, "kept", Node::is_dirty_modify).await;
        assert_eq!(modifies, N, "the unchanged files are marked");
        for file in &kept {
            std::fs::remove_file(instance.path.join(file)).expect("the delete on disk");
        }
        let (signature, steps) = dirtied_counting(&instance, "kept").await;
        assert!(steps < 3 * N as u64, "the deleted files took {steps} steps");
        let deletes = children_marked(&instance, signature, "kept", Node::is_dirty_delete).await;
        assert_eq!(deletes, N, "the deleted files are marked deleted");
    })
    .await;
}

/// Marking dirty the removal of many files marked dirty as added, in a directory holding a staged
/// file listed ahead of them, clears the marks above each removal in a few steps through the
/// directory's children: the walk stops at the staged file, for which the directory keeps its
/// staged bit, rather than reading every child to hash them each time.
#[tokio::test]
async fn reverting_adds_beside_a_staged_file_steps_through_the_directory_a_few_times_each() {
    with_instance(|instance| async move {
        const N: usize = 256;
        committed(&instance, &["d/seed", "other.txt"]).await;
        let added = files_in("d", N);
        written(
            &instance,
            &added.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        dirtied(&instance, "d").await;
        written(&instance, &["d/staged.txt"]);
        stage_path(&instance, "d/staged.txt").await;
        for path in &added {
            std::fs::remove_file(instance.path.join(path)).expect("the removal on disk");
        }
        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_walk_steps();
        let signature = dirty(
            instance.repository.clone(),
            LoreArray::from_vec(
                added
                    .iter()
                    .map(|path| LoreString::from(&instance.path.join(path)))
                    .collect(),
            ),
        )
        .await
        .expect("the dirty marks");
        let steps = step_counting::thread_walk_steps() - before;
        assert!(
            steps < 8 * N as u64,
            "the removals took {steps} steps through children"
        );
        let adds = children_marked(&instance, signature, "d", |node| {
            node.is_dirty_add() && !node.is_staged()
        })
        .await;
        assert_eq!(adds, 0, "the removed files leave the staged tree");
    })
    .await;
}

/// Marking dirty the removal of many files marked dirty as added, in a directory a staged move took
/// a committed file out of, clears the marks above each removal in a few steps through the
/// directory's children: a file that leaves unstaged carried no staged bit up, so the directory's
/// bare bit, kept for its rehash, is not weighed again for each.
#[tokio::test]
async fn reverting_adds_in_a_directory_a_staged_move_left_steps_through_it_a_few_times_each() {
    with_instance(|instance| async move {
        const N: usize = 256;
        committed(&instance, &["d/seed", "other.txt"]).await;
        let added = files_in("d", N);
        written(
            &instance,
            &added.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        dirtied(&instance, "d").await;
        staged_moved(&instance, "d/seed", "seed").await;
        for path in &added {
            std::fs::remove_file(instance.path.join(path)).expect("the removal on disk");
        }
        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_walk_steps();
        let signature = dirty(
            instance.repository.clone(),
            LoreArray::from_vec(
                added
                    .iter()
                    .map(|path| LoreString::from(&instance.path.join(path)))
                    .collect(),
            ),
        )
        .await
        .expect("the dirty marks");
        let steps = step_counting::thread_walk_steps() - before;
        assert!(
            steps < 8 * N as u64,
            "the removals took {steps} steps through children"
        );
        let adds = children_marked(&instance, signature, "d", |node| {
            node.is_dirty_add() && !node.is_staged()
        })
        .await;
        assert_eq!(adds, 0, "the removed files leave the staged tree");
    })
    .await;
}

/// Marking dirty a directory of new subdirectories, half of them empty and half holding a new file,
/// adds a node for each, counted as the walk's own add, so the walk steps through each child a few
/// times at most and marks each subdirectory added.
#[tokio::test]
async fn dirtying_a_directory_of_new_directories_steps_through_each_a_few_times_at_most() {
    with_instance(|instance| async move {
        const N: usize = 256;
        committed(&instance, &["wide/seed"]).await;
        for index in 0..N {
            made_directory(&instance, &format!("wide/d{index}"));
            if index % 2 == 0 {
                written(&instance, &[&format!("wide/d{index}/file")]);
            }
        }
        let (signature, steps) = dirtied_counting(&instance, "wide").await;
        assert!(
            steps < 4 * N as u64,
            "the new directories took {steps} steps"
        );
        let adds = children_marked(&instance, signature, "wide", |node| {
            node.is_directory() && node.is_dirty_add()
        })
        .await;
        assert_eq!(adds, N, "the new directories are marked added");
    })
    .await;
}

/// Marking dirty the removal of many subdirectories marked dirty as added in a wide directory
/// keeps the directory's chain mark valid across each exclusive directory discard, so the
/// removals step through the directory a few times per child rather than re-listing each time.
#[tokio::test]
async fn reverting_added_subdirectories_in_a_wide_directory_steps_a_few_times_each() {
    with_instance(|instance| async move {
        const N: usize = 128;
        committed(&instance, &["wide/seed", "other.txt"]).await;
        let mut dirs = Vec::with_capacity(N);
        for index in 0..N {
            let dir = format!("wide/sub{index:03}");
            made_directory(&instance, &dir);
            written(&instance, &[&format!("{dir}/f.txt")]);
            dirs.push(dir);
        }
        dirtied(&instance, "wide").await;
        for dir in &dirs {
            std::fs::remove_dir_all(instance.path.join(dir)).expect("the removal on disk");
        }
        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_walk_steps();
        let signature = dirty(
            instance.repository.clone(),
            LoreArray::from_vec(
                dirs.iter()
                    .map(|path| LoreString::from(&instance.path.join(path)))
                    .collect(),
            ),
        )
        .await
        .expect("the dirty marks");
        let steps = step_counting::thread_walk_steps() - before;
        assert!(
            steps < 8 * N as u64,
            "the subdirectory removals took {steps} steps through children"
        );
        let adds = children_marked(&instance, signature, "wide", |node| {
            node.is_directory() && node.is_dirty_add()
        })
        .await;
        assert_eq!(adds, 0, "the removed subdirectories leave the staged tree");
    })
    .await;
}

/// Two new names in one directory differing only in case, as a case-sensitive file system holds
/// them side by side, take one node: the second finds the node added for the first, which the
/// directory's listing, taken before that add, lacks. A case-insensitive file system holds one of
/// the names, which takes one node all the same.
#[tokio::test]
async fn two_new_case_variants_in_one_directory_take_one_node() {
    with_instance(|instance| async move {
        committed(&instance, &["d/seed"]).await;
        written(&instance, &["d/Rock.mesh", "d/rock.mesh"]);
        let (signature, _) = dirtied_counting(&instance, "d").await;
        let staged = State::deserialize(instance.repository.clone(), signature)
            .await
            .expect("the staged state");
        let d = staged
            .find_node_link(instance.repository.clone(), "d")
            .await
            .expect("d")
            .node;
        let children = staged
            .node_children_with_name_hash(instance.repository.clone(), d)
            .await
            .expect("d's children");
        let variants = children
            .iter()
            .filter(|&&(_, name_hash)| name_hash == hash_string("rock.mesh"))
            .count();
        assert_eq!(variants, 1, "d's children: {children:?}");
    })
    .await;
}

/// Two new directories differing only in case, as a case-sensitive file system holds them side by
/// side, where the staged tree holds their name twice, as a committed file staged for delete and
/// as the directory staged in its place: each takes the directory, as a search of the chain does,
/// whichever the file system lists first, so the file new in each is added below the directory.
/// The directory holds more entries than the walk searches for, so it is listed. A
/// case-insensitive file system holds one of the names, so the test has nothing to check there.
#[tokio::test]
async fn case_variants_of_a_staged_type_change_each_take_the_directory() {
    with_instance(|instance| async move {
        if crate::helper::case_insensitive(&instance.path) {
            return;
        }
        let seeds = files_in("d", SEARCHED_CHILDREN);
        let committing: Vec<&str> = ["d/x"]
            .into_iter()
            .chain(seeds.iter().map(String::as_str))
            .collect();
        let first = committed(&instance, &committing).await;
        let d = node_id_at(&instance, &first, "d").await;
        std::fs::remove_file(instance.path.join("d/x")).expect("the delete on disk");
        made_directory(&instance, "d/x");
        let typed = stage_path(&instance, "d").await;
        assert_eq!(
            children_named(&instance, &typed, d, "x").await,
            2,
            "the type change holds the name twice"
        );
        written(&instance, &["d/x/lower", "d/X/upper"]);
        let staged = dirtied(&instance, "d").await;
        for path in ["d/x/lower", "d/x/upper"] {
            assert!(
                fixture_holds(&instance, &staged, path).await,
                "{path} is added below the directory"
            );
        }
    })
    .await;
}

/// A directory the staged tree holds as a directory and the current tree as a link, to a revision
/// the store lacks, is walked without the linked State: a node that is not a directory lists no
/// children, as a search of it finds none, so the walk marks the new files below the directory.
/// One new file the walk searches for, and more it lists the directory for.
#[tokio::test]
async fn a_directory_the_current_tree_holds_as_a_link_is_walked_without_the_linked_state() {
    for count in [1, SEARCHED_CHILDREN + 1] {
        a_directory_held_as_a_link_is_walked(count).await;
    }
}

/// The walk of [`a_directory_the_current_tree_holds_as_a_link_is_walked_without_the_linked_state`]
/// with `count` new files.
async fn a_directory_held_as_a_link_is_walked(count: usize) {
    with_instance(|instance| async move {
        let added = files_in("lib", count);
        written(
            &instance,
            &added.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let repository = instance.repository.clone();
        let current = State::new();
        let link = Node {
            flags: NodeFlags::Link.bits(),
            name_hash: hash_string("lib"),
            child: ROOT_NODE,
            address: lore_base::types::Address {
                hash: Hash::from_u64(0x11b),
                context: uuid::Uuid::now_v7().into(),
            },
            ..Default::default()
        };
        current
            .node_add(repository.clone(), ROOT_NODE, link, "lib")
            .await
            .expect("the link");
        let staged = State::new();
        staged
            .node_add(
                repository.clone(),
                ROOT_NODE,
                Node {
                    name_hash: hash_string("lib"),
                    ..Default::default()
                },
                "lib",
            )
            .await
            .expect("the directory");
        let walk = DirtyWalk::new(
            repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation")
                .read_operation()
                .clone(),
            repository.clone(),
            current,
            staged.clone(),
            Arc::new(DirtyStats::default()),
            None,
        )
        .await
        .expect("reading the link registry");
        let walk = CheckedWalk::new(walk, FileCheck::MarkEvery);
        let root = DirtyNodes {
            current: ROOT_NODE,
            staged: ROOT_NODE,
        };

        dirty_directory(
            &walk,
            root,
            StagedParent {
                base: ROOT_NODE,
                names: None,
            },
            &RelativePath::new(),
            (FilterStates::ROOT, false),
        )
        .await
        .expect("the walk reads no linked State");

        for path in &added {
            assert!(
                fixture_holds(&instance, &staged, path).await,
                "{count}: {path}"
            );
        }
    })
    .await;
}

/// A walk holds its current State as the base of its staged tree, so a node's return to the place
/// the current revision holds it at reads that revision from the walk rather than again.
#[tokio::test]
async fn a_walk_holds_its_current_state_as_the_base_of_its_staged_tree() {
    with_instance(|instance| async move {
        let current = committed(&instance, &["a.txt"]).await;
        let staged = State::deserialize(instance.repository.clone(), current.revision())
            .await
            .expect("a staged tree of the revision");
        DirtyWalk::new(
            instance
                .repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation")
                .read_operation()
                .clone(),
            instance.repository.clone(),
            current.clone(),
            staged.clone(),
            Arc::new(DirtyStats::default()),
            None,
        )
        .await
        .expect("a walk");

        let base = staged
            .base(&instance.repository, current.revision())
            .await
            .expect("the base");
        assert!(Arc::ptr_eq(&base, &current), "the base was read again");
    })
    .await;
}

/// A node that went back to its committed place is spelled as the walk spells its paths: as the
/// tree holds it for the instance's own walk, and below the mount a layer's or link's walk spells
/// them from where the tree holds it below the mount's source, a mount whose last names are its
/// source's among them, and nowhere elsewhere.
#[test]
fn a_returned_node_is_spelled_below_the_walks_mount() {
    let path = |spelled: &str| RelativePath::new_from_initial_path(spelled).expect("a path");
    for (mount, tree, expected) in [
        (None, "t/x", Some("t/x")),
        (None, "t", Some("t")),
        (Some(("m", "src")), "src/t/x", Some("m/t/x")),
        (Some(("m", "src")), "src", Some("m")),
        (Some(("m", "SRC")), "src/t", Some("m/t")),
        (Some(("m", "")), "t/x", Some("m/t/x")),
        (Some(("m", "src")), "elsewhere/t", None),
        (Some(("m", "src")), "srcs/t", None),
        (
            Some(("vendor/src", "src")),
            "src/t/x",
            Some("vendor/src/t/x"),
        ),
        (Some(("vendor/src", "src")), "elsewhere/t", None),
    ] {
        let mounted = mount.map(|(at, source)| Mount {
            at: path(at),
            source: path(source),
        });
        assert_eq!(
            spelled_as_walked(mounted.as_ref(), tree)
                .as_ref()
                .map(RelativePath::as_str),
            expected,
            "mounted {mount:?}, back at {tree}"
        );
    }
}

/// A walk marking a directory `lore dirty move` moved deleted, once the working tree lacks it,
/// returns it to its committed place and asks the view of its children there: below a directory
/// whose contents the view leaves out, they stay as they are, as the working tree lacks them
/// without their having been deleted.
#[tokio::test]
async fn a_returned_directory_marked_deleted_leaves_the_children_its_view_excludes() {
    with_instance(|instance| async move {
        let first = committed(&instance, &["t/a", "t/b", "other.txt"]).await;
        let held = tree_paths(&instance, &first).await;
        let viewed = Arc::new(
            instance
                .repository
                .to_filter_context(Arc::new(crate::helper::test_filter(&[], &["/t/*"]))),
        );
        for file in ["t/a", "t/b"] {
            std::fs::remove_file(instance.path.join(file)).expect("the view's absence on disk");
        }
        std::fs::rename(instance.path.join("t"), instance.path.join("u")).expect("the move");
        lore_revision::file::dirty::dirty_move(
            viewed.clone(),
            instance.path.join("t").to_string_lossy().into_owned(),
            instance.path.join("u").to_string_lossy().into_owned(),
        )
        .await
        .expect("the dirty move");
        std::fs::remove_dir(instance.path.join("u")).expect("the delete on disk");

        let signature = lore_revision::file::dirty::dirty(
            viewed,
            LoreArray::from_vec(vec![LoreString::from(&instance.path.join("u"))]),
        )
        .await
        .expect("the walk");
        let state = State::deserialize(instance.repository.clone(), signature)
            .await
            .expect("the staged state");

        let t = node_at(&instance, &state, "t").await;
        assert!(t.is_dirty_delete(), "t, flags {:#x}", t.flags);
        for file in ["t/a", "t/b"] {
            let node = state
                .node(instance.repository.clone(), held[file])
                .await
                .expect("the file");
            assert!(
                !node.is_dirty_delete(),
                "{file} is marked deleted, flags {:#x}",
                node.flags
            );
        }
    })
    .await;
}

/// A walk discarding a directory staged as added and marked dirty, once the working tree lacks
/// it, leaves a node a staged move took into it to leave the tree with it, as a commit of the
/// directory gone takes it, rather than return it with its staged move.
#[tokio::test]
async fn a_discarded_added_directory_takes_a_node_staged_as_moved_into_it() {
    with_instance(|instance| async move {
        let first = committed(&instance, &["a.txt", "other.txt"]).await;
        let held = tree_paths(&instance, &first).await;
        written(&instance, &["n/k"]);
        stage_path(&instance, "n/k").await;
        staged_moved(&instance, "a.txt", "n/a.txt").await;
        written(&instance, &["n/d"]);
        let marked = dirtied(&instance, "n/d").await;
        let n = node_at(&instance, &marked, "n").await;
        assert!(n.is_dirty_add() && n.is_staged(), "n, flags {:#x}", n.flags);
        removed_directory(&instance, "n");

        let state = dirtied(&instance, "n").await;

        assert!(!fixture_holds(&instance, &state, "n").await, "n is held");
        assert!(
            !fixture_holds(&instance, &state, "a.txt").await,
            "a.txt went back, flags {:#x}",
            node_at(&instance, &state, "a.txt").await.flags
        );
        assert!(
            state
                .node(instance.repository.clone(), held["a.txt"])
                .await
                .expect("the slot")
                .is_discarded(),
            "a.txt's node stays in the tree"
        );
    })
    .await;
}

/// A walk of a directory where a file marked dirty as added now stands as a directory marks the
/// file's node deleted, which discards it, and adds the directory in its place, whether the walk
/// searches the directory's chain or lists it for more entries than it searches.
#[tokio::test]
async fn a_walk_takes_a_directory_where_a_file_marked_added_stood() {
    for width in [0, SEARCHED_CHILDREN + 1] {
        with_instance(|instance| async move {
            let mut files = vec!["a/k".to_string(), "other.txt".to_string()];
            files.extend((0..width).map(|index| format!("a/p{index}")));
            let files: Vec<&str> = files.iter().map(String::as_str).collect();
            committed(&instance, &files).await;
            written(&instance, &["a/x"]);
            dirtied(&instance, "a/x").await;
            std::fs::remove_file(instance.path.join("a/x")).expect("the delete on disk");
            written(&instance, &["a/x/y"]);

            let state = dirtied(&instance, "a").await;

            let a = node_id_at(&instance, &state, "a").await;
            assert_eq!(
                children_named(&instance, &state, a, "x").await,
                1,
                "{width}: the nodes at a/x"
            );
            let x = node_at(&instance, &state, "a/x").await;
            assert!(
                x.is_directory() && x.is_dirty_add(),
                "{width}: a/x, flags {:#x}",
                x.flags
            );
            assert!(
                fixture_holds(&instance, &state, "a/x/y").await,
                "{width}: a/x/y"
            );
        })
        .await;
    }
}

/// The paths a walk of the whole working tree marks deleted under the view `view`, the revision
/// holding `files` and the working tree lacking each directory of `removed`, as a clone under the
/// view leaves it or a user removes it.
async fn deleted_under_view(view: &[&str], files: &[&str], removed: &[&str]) -> Vec<String> {
    let mut marked = Vec::new();
    let marked_out = &mut marked;
    with_instance(|instance| async move {
        committed(&instance, files).await;
        for directory in removed {
            removed_directory(&instance, directory);
        }
        let viewed = Arc::new(
            instance
                .repository
                .to_filter_context(Arc::new(crate::helper::test_filter(&[], view))),
        );
        let signature = lore_revision::file::dirty::dirty(
            viewed,
            LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
        )
        .await
        .expect("the walk");
        let state = State::deserialize(instance.repository.clone(), signature)
            .await
            .expect("the staged state");
        *marked_out = crate::dirty_move_fixture::dirty_marks(&instance, &state)
            .await
            .into_iter()
            .filter(|(_, _, marks)| {
                *marks & NodeFlags::DirtyDelete.bits() == NodeFlags::DirtyDelete.bits()
            })
            .map(|(path, ..)| path)
            .collect();
    })
    .await;
    marked
}

/// `lore dirty .` marks nothing deleted for a directory the view excludes that the working tree
/// lacks and that holds nothing the view keeps: one a wildcard re-inclusion only could reach
/// below, as with `/*` and `!*/Saved/Config/` and no `Saved/Config` in the revision, and one
/// holding only files a re-inclusion of an extension leaves out.
#[tokio::test]
async fn a_walk_marks_nothing_for_an_excluded_directory_holding_nothing_kept() {
    assert_eq!(
        deleted_under_view(
            &["/*", "!*/Saved/Config/"],
            &["Engine/Build/b.txt"],
            &["Engine"]
        )
        .await,
        Vec::<String>::new(),
        "under a wildcard re-inclusion"
    );
    assert_eq!(
        deleted_under_view(&["**", "!/a/**/*.bat"], &["a/b/x.txt", "a/y.bat"], &["a/b"]).await,
        Vec::<String>::new(),
        "under a re-inclusion of an extension"
    );
}

/// A walk marks deleted a directory the working tree lacks that the view names, whatever it holds,
/// or that holds a kept file, with each directory above it, and nothing for a directory the view
/// keeps without naming it that holds nothing kept, as no operation created it: `a/b`, which a
/// line names, below a parent the walk removes too or one that stands, and not nested directories
/// holding only files extension rules exclude, `a` under `/a/**`, or `foo/bar/something` under
/// `/foo/`, `!/foo/bar/`, `/foo/bar/something/specific/`, which holds only the excluded
/// `specific`.
#[tokio::test]
async fn a_walk_marks_deleted_a_named_directory_and_those_above_a_kept_file() {
    type Case = (
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );
    let cases: &[Case] = &[
        (
            &["**", "!/a/b/", "/a/b/*"],
            &["a/b/x.txt"],
            &["a"],
            &["a", "a/b"],
        ),
        (
            &["*.bat"],
            &["a/b/kept.txt", "a/b/y.bat", "a/z.bat"],
            &["a"],
            &["a", "a/b", "a/b/kept.txt"],
        ),
        (
            &["**", "!/a/b/", "/a/b/*"],
            &["a/b/x.txt", "a/z.txt"],
            &["a/b"],
            &["a/b"],
        ),
        (
            &["*.bat"],
            &["a/b/c/x.bat", "a/b/y.bat", "a/kept.txt"],
            &["a/b"],
            &[],
        ),
        (&["/a/**"], &["a/x.txt", "c.txt"], &["a"], &[]),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            &["foo/bar/b.txt", "foo/bar/something/specific/s.txt"],
            &["foo/bar/something"],
            &[],
        ),
    ];
    for (view, files, removed, deleted) in cases {
        assert_eq!(
            deleted_under_view(view, files, removed).await,
            *deleted,
            "{view:?} with {removed:?} removed"
        );
    }
}

/// Marks the working tree's `paths` dirty, checking each file the current revision holds against
/// its modified-time record.
async fn checked(instance: &TestRepository, paths: &[&str]) -> Arc<State> {
    let signature = check_dirty(
        instance.repository.clone(),
        LoreArray::from_vec(
            paths
                .iter()
                .map(|path| LoreString::from(&instance.path.join(path)))
                .collect(),
        ),
    )
    .await
    .expect("the paths checked and marked");
    staged(instance, signature).await
}

/// Records the time the working tree's `path` holds, as a sync records the files it writes,
/// however recently it was written: a commit leaves a file written in the tick of the filesystem
/// clock it reads as it begins with no record.
async fn recorded(instance: &TestRepository, path: &str) {
    let mtime = lore_revision::util::fs::file_mtime(
        &std::fs::metadata(instance.path.join(path)).expect("the file's metadata"),
    );
    lore_revision::state::file_modified_time_store(
        instance.repository.clone(),
        &crate::helper::relative_path(path),
        mtime,
    )
    .await;
}

/// Sets the modified time of the working tree's `path` to `mtime`.
fn set_modified(instance: &TestRepository, path: &str, mtime: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(instance.path.join(path))
        .expect("the file opened")
        .set_modified(mtime)
        .expect("the modified time set");
}

/// The modified time of the working tree's `path`.
fn modified(instance: &TestRepository, path: &str) -> std::time::SystemTime {
    std::fs::metadata(instance.path.join(path))
        .expect("the file's metadata")
        .modified()
        .expect("the modified time")
}

/// A directory checked against the records leaves unmarked the file whose time matches its record,
/// and marks the one whose time moved though its content did not: the content is never read.
#[tokio::test]
async fn checking_records_marks_only_the_file_whose_time_moved() {
    with_instance(|instance| async move {
        committed(&instance, &["d/same.txt", "d/touched.txt"]).await;
        recorded(&instance, "d/same.txt").await;
        recorded(&instance, "d/touched.txt").await;
        let at = modified(&instance, "d/touched.txt");
        set_modified(
            &instance,
            "d/touched.txt",
            at + std::time::Duration::from_secs(1),
        );

        let staged = checked(&instance, &["d"]).await;
        let same = node_at(&instance, &staged, "d/same.txt").await;
        assert!(!same.is_dirty(), "d/same.txt: flags {:#x}", same.flags);
        let touched = node_at(&instance, &staged, "d/touched.txt").await;
        assert!(
            touched.is_dirty_modify(),
            "d/touched.txt: flags {:#x}",
            touched.flags
        );
    })
    .await;
}

/// A file whose size changed is marked though its time matches its record.
#[tokio::test]
async fn checking_records_marks_a_file_whose_size_changed_at_its_recorded_time() {
    with_instance(|instance| async move {
        committed(&instance, &["f.txt"]).await;
        recorded(&instance, "f.txt").await;
        let at = modified(&instance, "f.txt");
        std::fs::write(
            instance.path.join("f.txt"),
            b"grown past its committed size",
        )
        .expect("the edit");
        set_modified(&instance, "f.txt", at);

        let staged = checked(&instance, &["f.txt"]).await;
        let node = node_at(&instance, &staged, "f.txt").await;
        assert!(node.is_dirty_modify(), "f.txt: flags {:#x}", node.flags);
    })
    .await;
}

/// A file with no modified-time record is marked, even at time zero, which a missing record reads
/// as: nothing vouches for it without reading it.
#[tokio::test]
async fn checking_records_marks_a_file_with_no_record() {
    with_instance(|instance| async move {
        committed(&instance, &["f.txt"]).await;
        lore_revision::state::file_modified_time_clear(
            instance.repository.clone(),
            &crate::helper::relative_path("f.txt"),
        )
        .await;
        set_modified(&instance, "f.txt", std::time::UNIX_EPOCH);

        let staged = checked(&instance, &["f.txt"]).await;
        let node = node_at(&instance, &staged, "f.txt").await;
        assert!(node.is_dirty_modify(), "f.txt: flags {:#x}", node.flags);
    })
    .await;
}

/// A file marked dirty whose time matches its record has its mark cleared, and the directory above
/// it with it, in the staged tree the call stores.
#[tokio::test]
async fn checking_records_clears_the_mark_of_a_file_matching_its_record() {
    with_instance(|instance| async move {
        committed(&instance, &["d/f.txt", "g.txt"]).await;
        dirtied(&instance, "g.txt").await;
        let marked = dirtied(&instance, "d/f.txt").await;
        assert!(
            node_at(&instance, &marked, "d/f.txt")
                .await
                .is_dirty_modify()
        );
        recorded(&instance, "d/f.txt").await;

        checked(&instance, &["d/f.txt"]).await;
        let staged = stored_staged(&instance).await;
        for path in ["d/f.txt", "d"] {
            let node = node_at(&instance, &staged, path).await;
            assert!(!node.is_dirty(), "{path}: flags {:#x}", node.flags);
        }
    })
    .await;
}

/// A file whose mode changed is marked though its size and time match its record.
#[cfg(unix)]
#[tokio::test]
async fn checking_records_marks_a_file_whose_mode_changed() {
    use std::os::unix::fs::PermissionsExt;

    with_instance(|instance| async move {
        committed(&instance, &["f.sh"]).await;
        recorded(&instance, "f.sh").await;
        let at = modified(&instance, "f.sh");
        std::fs::set_permissions(
            instance.path.join("f.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("the mode set");
        set_modified(&instance, "f.sh", at);

        let staged = checked(&instance, &["f.sh"]).await;
        let node = node_at(&instance, &staged, "f.sh").await;
        assert!(node.is_dirty_modify(), "f.sh: flags {:#x}", node.flags);
    })
    .await;
}

/// The staged tree the instance's staged anchor names, where it has one.
async fn anchored_staged(instance: &TestRepository) -> Option<Arc<State>> {
    State::deserialize_current_and_staged(instance.repository.clone())
        .await
        .expect("the states")
        .1
}

/// The staged tree the instance's staged anchor names.
async fn stored_staged(instance: &TestRepository) -> Arc<State> {
    anchored_staged(instance).await.expect("the staged anchor")
}

/// A file renamed with `lore dirty move` to its own name in another case keeps its move mark where
/// its time matches its record: the current revision holds it at that path, its name folding the
/// same, and a clear would drop the rename.
#[tokio::test]
async fn checking_records_keeps_the_move_of_a_file_renamed_in_case() {
    with_instance(|instance| async move {
        committed(&instance, &["r1", "other.txt"]).await;
        dirty_moved(&instance, "r1", "R1").await;
        recorded(&instance, "R1").await;

        checked(&instance, &["R1"]).await;
        let node = node_at(&instance, &*stored_staged(&instance).await, "R1").await;
        assert!(
            node.is_dirty_move() && !node.is_dirty_modify(),
            "R1: flags {:#x}",
            node.flags
        );
    })
    .await;
}

/// A file renamed in the working tree to its own name in another case, with no move marked, keeps
/// its mark though its size and time match its record: the trees hold it by its old spelling, and
/// a clear would drop the rename.
#[tokio::test]
async fn checking_records_keeps_the_mark_of_a_file_renamed_in_case_alone() {
    with_instance(|instance| async move {
        committed(&instance, &["r1", "other.txt"]).await;
        recorded(&instance, "r1").await;
        crate::dirty_move_fixture::rename(&instance, "r1", "R1");
        dirtied(&instance, "R1").await;

        checked(&instance, &["R1"]).await;
        let node = node_at(&instance, &*stored_staged(&instance).await, "r1").await;
        assert!(node.is_dirty_modify(), "r1: flags {:#x}", node.flags);
    })
    .await;
}

/// A directory checked against the records marks a file in it renamed in the working tree to its
/// own name in another case, though its size and time match its record: the directory's listing
/// spells the name as the file system holds it, and the current revision holds the old spelling.
#[tokio::test]
async fn checking_records_of_a_directory_marks_a_file_renamed_in_case_alone() {
    with_instance(|instance| async move {
        committed(&instance, &["d/r1", "other.txt"]).await;
        recorded(&instance, "d/r1").await;
        crate::dirty_move_fixture::rename(&instance, "d/r1", "d/R1");

        let staged = checked(&instance, &["d"]).await;
        let node = node_at(&instance, &staged, "d/r1").await;
        assert!(node.is_dirty_modify(), "d/r1: flags {:#x}", node.flags);
    })
    .await;
}

/// A file named in another case than the one the file system and the trees hold it by has its mark
/// cleared where its size and time match its record: the spelling a caller gives is not the file's.
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn checking_records_clears_the_mark_of_a_file_named_in_another_case() {
    with_instance(|instance| async move {
        committed(&instance, &["r1", "other.txt"]).await;
        dirtied(&instance, "other.txt").await;
        dirtied(&instance, "r1").await;
        recorded(&instance, "r1").await;

        checked(&instance, &["R1"]).await;
        let node = node_at(&instance, &*stored_staged(&instance).await, "r1").await;
        assert!(!node.is_dirty(), "r1: flags {:#x}", node.flags);
    })
    .await;
}

/// A staged rebase onto a revision the working tree holds keeps the mark of a file renamed in the
/// working tree to its own name in another case, though its content matches the revision's: the
/// trees hold it by its old spelling.
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn a_rebase_keeps_the_mark_of_a_file_renamed_in_case_alone() {
    with_instance(|instance| async move {
        committed(&instance, &["r1", "other.txt"]).await;
        crate::dirty_move_fixture::rename(&instance, "r1", "R1");
        let staged = dirtied(&instance, "R1").await.revision();
        let (current, _) = lore_revision::instance::load_current_anchor_boxed(&instance.repository)
            .await
            .expect("the current anchor");

        let rebased = lore_revision::state::rebase_staged_state(
            instance.repository.clone(),
            staged,
            current,
            false,
        )
        .await
        .expect("the rebase");
        assert!(rebased.is_some(), "the rebased marks");
    })
    .await;
}

/// A file staged and marked dirty again keeps both marks where its time matches its record: a
/// clear would leave the staged edit unmarked as dirty.
#[tokio::test]
async fn checking_records_keeps_the_marks_of_a_staged_file() {
    with_instance(|instance| async move {
        committed(&instance, &["f.txt", "g.txt"]).await;
        let at = modified(&instance, "f.txt");
        std::fs::write(instance.path.join("f.txt"), b"staged edit").expect("the edit");
        stage_path(&instance, "f.txt").await;
        std::fs::write(instance.path.join("f.txt"), b"f.txt").expect("the edit undone");
        set_modified(&instance, "f.txt", at);
        let marked = dirtied(&instance, "f.txt").await;
        let node = node_at(&instance, &marked, "f.txt").await;
        assert!(
            node.is_staged() && node.is_dirty(),
            "f.txt before: flags {:#x}",
            node.flags
        );
        recorded(&instance, "f.txt").await;

        checked(&instance, &["f.txt"]).await;
        let node = node_at(&instance, &*stored_staged(&instance).await, "f.txt").await;
        assert!(
            node.is_staged() && node.is_dirty(),
            "f.txt: flags {:#x}",
            node.flags
        );
    })
    .await;
}

/// A directory checked against the records clears the mark of a file in it that matches its
/// record, and keeps the directory marked over a file in it still marked.
#[tokio::test]
async fn checking_records_of_a_directory_clears_a_matching_mark_beside_a_kept_one() {
    with_instance(|instance| async move {
        committed(&instance, &["d/a.txt", "d/b.txt", "g.txt"]).await;
        dirtied(&instance, "d/a.txt").await;
        dirtied(&instance, "d/b.txt").await;
        recorded(&instance, "d/a.txt").await;
        recorded(&instance, "d/b.txt").await;
        let at = modified(&instance, "d/b.txt");
        set_modified(&instance, "d/b.txt", at + std::time::Duration::from_secs(1));

        checked(&instance, &["d"]).await;
        let staged = stored_staged(&instance).await;
        let cleared = node_at(&instance, &staged, "d/a.txt").await;
        assert!(!cleared.is_dirty(), "d/a.txt: flags {:#x}", cleared.flags);
        let kept = node_at(&instance, &staged, "d/b.txt").await;
        assert!(kept.is_dirty_modify(), "d/b.txt: flags {:#x}", kept.flags);
        let directory = node_at(&instance, &staged, "d").await;
        assert!(directory.is_dirty(), "d: flags {:#x}", directory.flags);
    })
    .await;
}

/// A directory whose last N children, in the order it holds them, are marked dirty behind N clean
/// ones, all matching their records, is checked in a few steps through its children per child at
/// most, where reading its children again for each cleared file reads the N clean ones each time,
/// N² steps, and leaves no child marked, nor itself.
#[tokio::test]
async fn checking_records_of_a_wide_directory_steps_through_each_child_a_few_times_at_most() {
    with_instance(|instance| async move {
        const N: usize = 256;
        let files = files_in("d", 2 * N);
        let committing: Vec<&str> = ["g.txt"]
            .into_iter()
            .chain(files.iter().map(String::as_str))
            .collect();
        let revision = committed(&instance, &committing).await;
        let dir = node_id_at(&instance, &revision, "d").await;
        let mut children =
            StateNodeChildrenIterator::new(revision.clone(), instance.repository.clone(), dir)
                .await
                .expect("the directory's children");
        let mut held = Vec::new();
        while let Some((child, _)) = children.next().await.expect("the next child") {
            held.push(child);
        }
        let mut marked = Vec::new();
        for &child in &held[N..] {
            let name = revision
                .node_name_clone(instance.repository.clone(), child)
                .await
                .expect("the child's name");
            marked.push(format!("d/{name}"));
        }
        dirtied(&instance, "g.txt").await;
        dirty(
            instance.repository.clone(),
            LoreArray::from_vec(
                marked
                    .iter()
                    .map(|path| LoreString::from(&instance.path.join(path)))
                    .collect(),
            ),
        )
        .await
        .expect("the dirty marks");
        for path in &files {
            recorded(&instance, path).await;
        }

        let before = steps_on_this_thread();
        checked(&instance, &["d"]).await;
        let steps = steps_on_this_thread() - before;
        assert!(steps < 12 * N as u64, "the check took {steps} steps");
        let staged = stored_staged(&instance).await;
        for path in files.iter().map(String::as_str).chain(["d"]) {
            let node = node_at(&instance, &staged, path).await;
            assert!(!node.is_dirty(), "{path}: flags {:#x}", node.flags);
        }
    })
    .await;
}

/// A directory whose last N subdirectories, in the order it holds them, each hold one file marked
/// dirty, behind N subdirectories each holding one file not marked, every file matching its
/// record, is checked in a few steps through its children per child at most, where each
/// subdirectory clearing the marks above it reads the N unmarked ones each time, N² steps, and
/// leaves no file marked, nor a subdirectory that held a marked one, nor itself.
#[tokio::test]
async fn checking_records_of_a_directory_of_directories_steps_through_each_child_a_few_times_at_most()
 {
    with_instance(|instance| async move {
        const N: usize = 128;
        let files: Vec<String> = (0..2 * N).map(|index| format!("d/s{index}/f")).collect();
        let committing: Vec<&str> = ["g.txt"]
            .into_iter()
            .chain(files.iter().map(String::as_str))
            .collect();
        let revision = committed(&instance, &committing).await;
        let dir = node_id_at(&instance, &revision, "d").await;
        let mut children =
            StateNodeChildrenIterator::new(revision.clone(), instance.repository.clone(), dir)
                .await
                .expect("the directory's children");
        let mut held = Vec::new();
        while let Some((child, _)) = children.next().await.expect("the next child") {
            held.push(child);
        }
        let mut subdirectories = Vec::new();
        for &child in &held[N..] {
            let name = revision
                .node_name_clone(instance.repository.clone(), child)
                .await
                .expect("the child's name");
            subdirectories.push(format!("d/{name}"));
        }
        let marked: Vec<String> = subdirectories
            .iter()
            .map(|subdirectory| format!("{subdirectory}/f"))
            .collect();
        dirtied(&instance, "g.txt").await;
        dirty(
            instance.repository.clone(),
            LoreArray::from_vec(
                marked
                    .iter()
                    .map(|path| LoreString::from(&instance.path.join(path)))
                    .collect(),
            ),
        )
        .await
        .expect("the dirty marks");
        for path in &files {
            recorded(&instance, path).await;
        }

        let before = steps_on_this_thread();
        checked(&instance, &["d"]).await;
        let steps = steps_on_this_thread() - before;
        assert!(steps < 24 * N as u64, "the check took {steps} steps");
        let staged = stored_staged(&instance).await;
        for path in files
            .iter()
            .chain(&subdirectories)
            .map(String::as_str)
            .chain(["d"])
        {
            let node = node_at(&instance, &staged, path).await;
            assert!(!node.is_dirty(), "{path}: flags {:#x}", node.flags);
        }
    })
    .await;
}

/// A file marked dirty as deleted that is back at its place, its time matching its record, has its
/// deletion mark cleared, and with no mark left, the staged anchor is deleted.
#[tokio::test]
async fn checking_records_clears_the_deletion_mark_of_a_file_back_at_its_place() {
    with_instance(|instance| async move {
        committed(&instance, &["f.txt", "g.txt"]).await;
        recorded(&instance, "f.txt").await;
        crate::dirty_move_fixture::rename(&instance, "f.txt", "f.away");
        let marked = dirtied(&instance, "f.txt").await;
        let node = node_at(&instance, &marked, "f.txt").await;
        assert!(
            node.is_dirty_delete(),
            "f.txt before: flags {:#x}",
            node.flags
        );
        crate::dirty_move_fixture::rename(&instance, "f.away", "f.txt");

        checked(&instance, &["f.txt"]).await;
        assert!(
            anchored_staged(&instance).await.is_none(),
            "the staged anchor is left with nothing marked"
        );
    })
    .await;
}

/// A record check that clears the last mark keeps the staged anchor where a merge is in progress
/// in the staged state: deleting it would drop the merge from the next commit.
#[tokio::test]
async fn checking_records_keeps_the_staged_merge_beside_the_last_cleared_mark() {
    with_instance(|instance| async move {
        committed(&instance, &["f.txt", "g.txt"]).await;
        dirtied(&instance, "f.txt").await;
        recorded(&instance, "f.txt").await;
        let merging = stored_staged(&instance).await;
        merging.set_merge();
        merging.mark_dirty();
        let merging = merging
            .serialize(instance.repository.clone(), &instance.write_token)
            .await
            .expect("the staged merge");
        lore_revision::instance::store_staged_anchor(&instance.repository, merging)
            .await
            .expect("the staged anchor");

        checked(&instance, &["f.txt"]).await;
        let staged = stored_staged(&instance).await;
        assert!(staged.is_merge(), "the staged merge");
        let node = node_at(&instance, &staged, "f.txt").await;
        assert!(!node.is_dirty(), "f.txt: flags {:#x}", node.flags);
    })
    .await;
}

/// Mounts `linked` at `mount`, staged, its tree holding the empty file `src/Intermediate`, which
/// the working tree holds there too.
async fn mounted(
    instance: &TestRepository,
    mount: &str,
    linked: lore_revision::lore::RepositoryId,
) {
    mount_intermediate_at(&instance.repository, mount, linked, true).await;
    std::fs::create_dir_all(instance.path.join(mount).join("src")).expect("mkdir");
    test_file_write(&instance.path.join(mount).join("src/Intermediate"), b"");
}

/// The revision the link mounted at `mount` pins in the tree the next commit takes.
async fn pinned(instance: &TestRepository, mount: &str) -> Hash {
    node_at(instance, &*next_tree(&instance.repository).await, mount)
        .await
        .address
        .hash
}

/// A record check of a file below one of two mounts of one linked folder keeps the mark an edit
/// below the other mount left on the node both expose, and each mount keeps its pin: the file
/// matching its record below one mount says nothing of its copy below the other.
#[tokio::test]
async fn checking_records_below_one_of_two_mounts_of_a_folder_keeps_the_mark_below_the_other() {
    with_instance(|instance| async move {
        committed(&instance, &["g.txt"]).await;
        let linked = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        for mount in ["m1", "m2"] {
            mounted(&instance, mount, linked).await;
        }
        test_commit(&instance, "Linked").await;
        let committed_pin = pinned(&instance, "m1").await;
        assert_eq!(
            pinned(&instance, "m2").await,
            committed_pin,
            "the mounts' pins"
        );
        test_file_write(&instance.path.join("m2/src/Intermediate"), b"edited");
        dirtied(&instance, "m2/src/Intermediate").await;
        let pins = (pinned(&instance, "m1").await, pinned(&instance, "m2").await);
        assert_ne!(pins.1, committed_pin, "the pin of the edit's mount");
        recorded(&instance, "m1/src/Intermediate").await;

        checked(&instance, &["m1/src/Intermediate"]).await;
        assert_eq!(
            (pinned(&instance, "m1").await, pinned(&instance, "m2").await),
            pins,
            "the mounts' pins after the check"
        );
        let edited = linked_node(
            &instance,
            &next_tree(&instance.repository).await,
            "m2/src/Intermediate",
        )
        .await
        .expect("the linked file");
        assert!(edited.is_dirty_modify(), "flags {:#x}", edited.flags);
    })
    .await;
}

/// A new file in a link marked dirty, removed and marked dirty again pins the link to its committed
/// revision: the linked tree holds nothing staged or marked, which a staged pin would carry.
#[tokio::test]
async fn dirtying_a_new_file_in_a_link_removed_again_pins_the_committed_revision() {
    with_instance(|instance| async move {
        committed(&instance, &["g.txt"]).await;
        mounted(
            &instance,
            "lib",
            lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        test_commit(&instance, "Linked").await;
        let committed_pin = pinned(&instance, "lib").await;
        written(&instance, &["lib/new.txt"]);
        dirtied(&instance, "lib/new.txt").await;
        assert_ne!(
            pinned(&instance, "lib").await,
            committed_pin,
            "the pin with the add"
        );
        removed(&instance, "lib/new.txt");

        dirtied(&instance, "lib/new.txt").await;
        assert_eq!(pinned(&instance, "lib").await, committed_pin, "the pin");
    })
    .await;
}

/// Mounts a layer at `lay`, drawn from the root of a revision of its own repository that holds
/// nothing, with nothing staged.
async fn layered(instance: &TestRepository) {
    #[derive(serde::Serialize)]
    struct LayerConfig {
        layers: Vec<lore_revision::layer::Layer>,
    }

    let layer = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
    let tree = State::new();
    tree.set_revision_number(1);
    let revision = tree
        .serialize(
            instance.repository.to_layer_context(layer).await,
            &instance.write_token,
        )
        .await
        .expect("the layer's revision");
    lore_revision::util::config::save(
        &LayerConfig {
            layers: vec![lore_revision::layer::Layer {
                target_path: "lay".to_string(),
                source_path: String::new(),
                repository: layer,
                metadata: None,
                current: revision,
                staged: Hash::default(),
            }],
        },
        lore_revision::layer::layer_config_path(&instance.repository).expect("the layer set path"),
    )
    .await
    .expect("the layer set");
}

/// The staged revision the instance's one layer pins, zero for none.
async fn layer_staged(instance: &TestRepository) -> Hash {
    lore_revision::layer::list(instance.repository.clone())
        .await
        .expect("the layers")[0]
        .staged
}

/// A new file in a layer marked dirty, removed and marked dirty again leaves the layer with no
/// staged revision: the layer holds nothing staged or marked, which the next commit would commit as
/// an empty revision of the layer.
#[tokio::test]
async fn dirtying_a_new_file_in_a_layer_removed_again_leaves_the_layer_unstaged() {
    with_instance(|instance| async move {
        committed(&instance, &["g.txt"]).await;
        layered(&instance).await;
        written(&instance, &["lay/new.txt"]);
        dirtied(&instance, "lay/new.txt").await;
        assert!(
            !layer_staged(&instance).await.is_zero(),
            "the layer's staged revision with the add"
        );
        removed(&instance, "lay/new.txt");

        dirtied(&instance, "lay/new.txt").await;
        assert!(
            layer_staged(&instance).await.is_zero(),
            "the layer's staged revision"
        );
    })
    .await;
}

/// A check of dirty marks, by a status or by [`check_dirty`], that clears the last mark below a
/// link keeps the link pinned to its staged revision where that revision carries a merge: the
/// committed revision the link would go back to carries none, so the next commit would leave the
/// merge out.
#[tokio::test]
async fn a_check_clearing_the_last_mark_below_a_link_carrying_a_merge_keeps_its_pin() {
    for by_status in [true, false] {
        with_instance(|instance| async move {
            committed(&instance, &["g.txt", "h.txt"]).await;
            let linked = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
            mounted(&instance, "lib", linked).await;
            test_commit(&instance, "Linked").await;
            let committed_pin = pinned(&instance, "lib").await;
            restaged(&instance, "h.txt").await;
            dirtied(&instance, "lib/src/Intermediate").await;
            recorded(&instance, "lib/src/Intermediate").await;
            let linked_repository = instance.repository.to_link_context(linked).await;
            let merging =
                State::deserialize(linked_repository.clone(), pinned(&instance, "lib").await)
                    .await
                    .expect("the linked staged state");
            merging.set_merge();
            merging.mark_dirty();
            let merging = merging
                .serialize(linked_repository.clone(), &instance.write_token)
                .await
                .expect("the linked merge");
            let parent = next_tree(&instance.repository).await;
            lore_revision::link::repin_staged_mounts(
                &parent,
                &instance.repository,
                linked,
                lore_revision::lore::BranchId::default(),
                merging,
                |_| true,
                None,
            )
            .await
            .expect("the link pinned to the merge");
            let parent = parent
                .serialize(instance.repository.clone(), &instance.write_token)
                .await
                .expect("the staged tree");
            lore_revision::instance::store_staged_anchor(&instance.repository, parent)
                .await
                .expect("the staged anchor");
            if by_status {
                statused(
                    &instance,
                    lore_revision::repository::status::StatusOptions {
                        staged: true,
                        scan: false,
                        check_dirty: true,
                        reset: false,
                        sync_point: false,
                        revision_only: false,
                        count: false,
                    },
                )
                .await;
            } else {
                checked(&instance, &["lib/src/Intermediate"]).await;
            }
            let pin = pinned(&instance, "lib").await;
            assert_ne!(pin, committed_pin, "status {by_status}: the link's pin");
            let cleared = linked_node(
                &instance,
                &next_tree(&instance.repository).await,
                "lib/src/Intermediate",
            )
            .await
            .expect("the linked file");
            assert!(
                !cleared.is_dirty(),
                "status {by_status}: flags {:#x}",
                cleared.flags
            );
            assert!(
                State::deserialize(linked_repository, pin)
                    .await
                    .expect("the pinned state")
                    .is_merge(),
                "status {by_status}: the pinned state's merge"
            );
        })
        .await;
    }
}

/// A copy marked dirty onto a name the directory holds, in its own spelling or another, fails as
/// invalid arguments and adds no node; onto a name the directory holds as deleted, it is added
/// under the copy's spelling, marked copied, beside the deleted node.
#[tokio::test]
async fn a_dirty_copy_onto_a_held_name_in_any_spelling_fails() {
    for destination in ["readme", "README", "Readme"] {
        with_instance(|instance| async move {
            committed(&instance, &["a.txt", "readme"]).await;
            let copied = dirty_copy(
                instance.repository.clone(),
                instance.path.join("a.txt").to_string_lossy().into_owned(),
                instance
                    .path
                    .join(destination)
                    .to_string_lossy()
                    .into_owned(),
            )
            .await;
            match copied {
                Err(error) => assert!(error.is_invalid_arguments(), "{destination}: {error}"),
                Ok(_) => panic!("{destination}: the copy succeeded"),
            }
            let tree = next_tree(&instance.repository).await;
            let held = folded_children(&instance, &tree, "readme").await;
            assert_eq!(held.len(), 1, "{destination}");
        })
        .await;
    }
    with_instance(|instance| async move {
        committed(&instance, &["a.txt", "readme"]).await;
        removed(&instance, "readme");
        dirtied(&instance, "readme").await;
        dirty_copy(
            instance.repository.clone(),
            instance.path.join("a.txt").to_string_lossy().into_owned(),
            instance.path.join("README").to_string_lossy().into_owned(),
        )
        .await
        .expect("a copy onto a deleted name");
        let held =
            folded_children(&instance, &*next_tree(&instance.repository).await, "readme").await;
        assert_eq!(held.len(), 2, "{held:?}");
        assert!(
            held.iter()
                .any(|(name, node)| name == "readme" && node.is_deleted()),
            "{held:?}"
        );
        assert!(
            held.iter()
                .any(|(name, node)| name == "README" && !node.is_deleted() && node.is_dirty_copy()),
            "{held:?}"
        );
        written(&instance, &["README"]);
        stage_path(&instance, "").await;
    })
    .await;
}

/// A copy marked dirty onto a name the directory holds live, behind a node of the name marked
/// deleted that comes first in the directory's chain, fails as invalid arguments and adds no node.
#[tokio::test]
async fn a_dirty_copy_onto_a_name_held_live_behind_a_deleted_node_fails() {
    with_instance(|instance| async move {
        committed(&instance, &["a.txt", "README"]).await;
        let tree = next_tree(&instance.repository).await;
        tree.node_add(
            instance.repository.clone(),
            ROOT_NODE,
            Node {
                flags: (NodeFlags::File | NodeFlags::DirtyDelete).bits(),
                name_hash: hash_string("readme"),
                ..Default::default()
            },
            "readme",
        )
        .await
        .expect("adding the deleted node");
        store_as_staged(&instance.repository, &tree).await;
        let held =
            folded_children(&instance, &*next_tree(&instance.repository).await, "readme").await;
        assert!(held[0].1.is_deleted(), "{held:?}");
        assert!(!held[1].1.is_deleted(), "{held:?}");

        let copied = dirty_copy(
            instance.repository.clone(),
            instance.path.join("a.txt").to_string_lossy().into_owned(),
            instance.path.join("Readme").to_string_lossy().into_owned(),
        )
        .await;
        match copied {
            Err(error) => assert!(error.is_invalid_arguments(), "{error}"),
            Ok(_) => panic!("the copy succeeded"),
        }
        assert_eq!(
            folded_children(&instance, &*next_tree(&instance.repository).await, "readme")
                .await
                .len(),
            2
        );
    })
    .await;
}
