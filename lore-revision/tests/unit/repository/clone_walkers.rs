// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixture setup writes a file directly to block a create: these tests exercise how the walk reacts to
// a working tree in a given state, not how that state is reached.
#![allow(clippy::disallowed_methods)]
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::error::AddressNotFound;
use lore_base::error::Cancelled;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::FragmentFlags;
use lore_base::types::RepositoryId;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterMode;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::test_util::PathCall;
use lore_revision::fs::filesystem_provider::test_util::PathHook;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::clone::walkers::Handout;
use lore_revision::repository::clone::walkers::LARGE_FILE_BYTES;
use lore_revision::repository::clone::walkers::Picked;
use lore_revision::repository::clone::walkers::TreePosition;
use lore_revision::repository::clone::walkers::TreeWalk;
use lore_revision::repository::clone::walkers::WalkCounts;
use lore_revision::repository::clone::walkers::WalkTree;
use lore_revision::repository::clone::walkers::Walked;
use lore_revision::repository::clone::walkers::WalkerLimits;
use lore_revision::repository::clone::*;
use lore_revision::stage::stage_single_node;
use lore_revision::state;
use lore_revision::state::State;
use lore_revision::state::StateNodeChildrenWithNameIterator;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;
use tokio::sync::watch;
use zerocopy::FromZeros;

use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_execution_with;
use crate::repository::test_helpers::caused_by;
use crate::repository::test_helpers::file_node;
use crate::repository::test_helpers::store_fragment;
use crate::repository::test_helpers::working_tree_repository_filtered;
use crate::repository::test_helpers::working_tree_repository_over;

/// Nodes a node block holds.
const SEGMENT: usize = lore_revision::node::BLOCK_NODE_COUNT;

/// Files of `fill/`, which pushes what is staged after it into the next node block.
const FILLER_FILES: usize = 3 * SEGMENT + 16;

/// How long a walk that should finish may take before the test fails rather than hangs.
const FINISHES_WITHIN: Duration = Duration::from_secs(30);

fn relative_path(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("Relative path")
}

/// An empty file whose content needs no store.
fn empty_file() -> Node {
    let mut node = Node::new_zeroed();
    node.flags = NodeFlags::File.bits();
    node
}

/// A link to a repository no remote serves, so cloning gives it up.
fn unreachable_link() -> Node {
    let mut node = Node::new_zeroed();
    node.flags = NodeFlags::Link.bits();
    node.address.context = RepositoryId::from([7; 16]).into();
    node
}

/// A walked file at `path`, as a walker posts one.
fn walked_file(repository: &Arc<RepositoryContext>, path: &str) -> CloneWorkItem {
    CloneWorkItem {
        repository: repository.clone(),
        node: empty_file(),
        repository_path: relative_path(path),
    }
}

async fn stage(repository: &Arc<RepositoryContext>, state: &Arc<State>, path: &str, node: Node) {
    stage_single_node(
        repository.clone(),
        state.clone(),
        relative_path(path),
        node,
        Arc::default(),
        None,
        FilterMode::empty(),
    )
    .await
    .expect("stage the node");
}

/// The node at `path` below the root.
async fn node_at(repository: &Arc<RepositoryContext>, state: &Arc<State>, path: &str) -> NodeID {
    let mut node = ROOT_NODE;
    for name in path.split('/') {
        node = state
            .find_subnode(repository.clone(), node, hash_string(name))
            .await
            .expect("the node resolves");
    }
    node
}

/// Sets the first child of the directory `node` where `first_child_of`, and otherwise the sibling
/// of `node`, to `to`, or to none.
async fn rewire(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node: NodeID,
    first_child_of: bool,
    to: Option<NodeID>,
) {
    let block_index = NodeBlock::index(node);
    let block = state
        .block_with_nametable(repository.clone(), block_index)
        .await
        .expect("the block reads back");
    {
        let mut writer = block.write_for_tests();
        let written = writer.node(Node::index(node));
        let link = to.unwrap_or(INVALID_NODE);
        if first_child_of {
            written.child = link;
        } else {
            written.sibling = link;
        }
        writer.mark_dirty();
    }
    state.block_modified_for_tests(block, block_index);
}

/// A state whose tree holds, at the root: `a/` with three files and a subdirectory `a/s/` holding
/// one, `skip/` with files the view `/skip/` excludes, the empty `empty/`, an unreachable link
/// `link`, [`FILLER_FILES`] files in `fill/`, each the file `fill`, `z/` holding `x0`, `x1` and
/// `x2`, and files `r0` to `r3`. `z`'s chain runs `x1`, `x0`, `x2`, with `x0` in the root's first
/// node block and `x1` and `x2` past `fill/` in the next, so it leaves a block and comes back.
async fn ordered_tree_filled(repository: &Arc<RepositoryContext>, fill: Node) -> Arc<State> {
    let state = State::new();
    for directory in ["a", "a/s", "skip", "empty", "fill", "z"] {
        stage(repository, &state, directory, Node::new_zeroed()).await;
    }
    for file in [
        "a/f1", "a/f2", "a/f3", "a/s/g", "skip/k1", "skip/k2", "z/x0",
    ] {
        stage(repository, &state, file, empty_file()).await;
    }
    stage(repository, &state, "link", unreachable_link()).await;
    for index in 0..FILLER_FILES {
        stage(repository, &state, &format!("fill/f{index:04}"), fill).await;
    }
    for file in ["z/x1", "z/x2", "r0", "r1", "r2", "r3"] {
        stage(repository, &state, file, empty_file()).await;
    }
    let [x0, x1, x2, z] = [
        node_at(repository, &state, "z/x0").await,
        node_at(repository, &state, "z/x1").await,
        node_at(repository, &state, "z/x2").await,
        node_at(repository, &state, "z").await,
    ];
    assert_ne!(NodeBlock::index(x0), NodeBlock::index(x1));
    assert_eq!(NodeBlock::index(x1), NodeBlock::index(x2));
    rewire(repository, &state, z, true, Some(x1)).await;
    rewire(repository, &state, x1, false, Some(x0)).await;
    rewire(repository, &state, x0, false, Some(x2)).await;
    rewire(repository, &state, x2, false, None).await;
    state
}

/// The files below the root in depth-first tree order, each directory's files in chain order
/// before its subdirectories, which follow in chain order. Directories named `skip` are left out.
async fn tree_order(repository: &Arc<RepositoryContext>, state: &Arc<State>) -> Vec<String> {
    let mut order = Vec::new();
    let mut directories = vec![(ROOT_NODE, RelativePath::new())];
    while let Some((directory, path)) = directories.pop() {
        let mut children =
            StateNodeChildrenWithNameIterator::new(state.clone(), repository.clone(), directory)
                .await
                .expect("list the directory");
        let mut subdirectories = Vec::new();
        while let Some((child, node, name)) = children.next().await.expect("list an entry") {
            let child_path = path.join(name);
            if node.is_file() {
                order.push(child_path.to_string());
            } else if node.is_directory() && !child_path.as_str().ends_with("skip") {
                subdirectories.push((child, child_path));
            }
        }
        directories.extend(subdirectories.into_iter().rev());
    }
    order
}

/// A context for cloning `state` into `repository`, with its own statistics.
async fn clone_context(repository: Arc<RepositoryContext>, state: Arc<State>) -> CloneContext {
    CloneContext {
        operation: repository
            .file_system()
            .begin_operation()
            .await
            .expect("Starting test operation"),
        repository,
        state,
        options: Arc::default(),
        stats: Arc::default(),
        modified_times: Arc::default(),
    }
}

/// A file whose content is `size` bytes, stored as more than one fragment.
fn multi_fragment_file(size: u64) -> Node {
    let node = Node {
        size,
        ..empty_file()
    };
    assert!(size > lore_base::types::FRAGMENT_SIZE_THRESHOLD as u64);
    node
}

/// A walked file at `path` whose content is `size` bytes, stored as more than one fragment.
fn walked_large_file(repository: &Arc<RepositoryContext>, path: &str, size: u64) -> CloneWorkItem {
    CloneWorkItem {
        node: multi_fragment_file(size),
        ..walked_file(repository, path)
    }
}

/// KiB in a GiB.
const GIB_KIB: usize = 1 << 20;

/// The default limits with `walkers` walkers, `held` files held, `slots` write tasks at once and
/// `batch` files per post.
fn limits(walkers: usize, held: usize, slots: usize, batch: usize) -> WalkerLimits {
    WalkerLimits {
        walkers,
        held,
        slots,
        batch,
        ..WalkerLimits::default()
    }
}

/// The default limits with `walkers` walkers.
fn walkers(walkers: usize) -> WalkerLimits {
    WalkerLimits {
        walkers,
        ..WalkerLimits::default()
    }
}

/// Clones what `ctx` holds with the walk within `limits`, failing the test where it takes longer
/// than [`FINISHES_WITHIN`].
async fn walked(ctx: CloneContext, limits: WalkerLimits) -> Result<(), CloneError> {
    walked_with(TreeWalk::recording(ctx, limits)).await
}

/// Runs `walk`, failing the test where it takes longer than [`FINISHES_WITHIN`].
async fn walked_with(walk: Arc<TreeWalk>) -> Result<(), CloneError> {
    tokio::time::timeout(FINISHES_WITHIN, walk.run())
        .await
        .expect("the walk finishes")
}

/// The files of `handed_out`, without the creates.
fn files_of(handed_out: Vec<String>) -> Vec<String> {
    handed_out
        .into_iter()
        .filter(|path| !path.ends_with('/'))
        .collect()
}

/// A hook that records the path of each file information call in order and holds each until
/// the sender is sent `true`, with the paths recorded.
fn file_infos_held_until_released(
    released: bool,
) -> (PathHook, watch::Sender<bool>, Arc<Mutex<Vec<String>>>) {
    let (release, receiver) = watch::channel(released);
    let paths = Arc::new(Mutex::new(Vec::new()));
    let recorded = paths.clone();
    let hook: PathHook = Arc::new(move |call, path| {
        let mut receiver = receiver.clone();
        if call == PathCall::FileInfo {
            recorded.lock().expect("record").push(path.to_string());
        }
        Box::pin(async move {
            if call == PathCall::FileInfo {
                receiver
                    .wait_for(|released| *released)
                    .await
                    .expect("the release is kept");
            }
        })
    });
    (hook, release, paths)
}

/// A repository writing nothing, whose working tree at `path` a provider with `hook` reads.
async fn hooked_repository(path: &Path, filter: Filter, hook: PathHook) -> Arc<RepositoryContext> {
    let provider: Arc<dyn FilesystemProvider> =
        Arc::new(TestFilesystemProvider::reading(path).with_path_hook(hook));
    working_tree_repository_over(path, filter, Some(provider)).await
}

/// A dry run.
fn dry_run() -> Arc<lore_revision::interface::ExecutionContext> {
    test_execution_with(LoreGlobalArgs {
        dry_run: 1,
        ..LoreGlobalArgs::default()
    })
}

/// Waits until `holds` answers true of `counts`, failing the test after [`FINISHES_WITHIN`].
async fn wait_for(counts: &WalkCounts, holds: impl Fn(&WalkCounts) -> bool) {
    tokio::time::timeout(FINISHES_WITHIN, async {
        while !holds(counts) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the walk reaches the state waited for");
}

/// With one walker, one write at a time and one file held, so each item is handed out as it
/// arrives, a dry run hands its files out in the order its walker posts them: depth-first tree
/// order, each directory's files in chain order before its subdirectories, across a chain that
/// leaves its node block and comes back, an excluded subtree, an empty directory and a link it
/// gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_walker_hands_out_the_files_in_depth_first_chain_order() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-order-");
            let (hook, _release, _) = file_infos_held_until_released(true);
            let repository = hooked_repository(
                temp.path(),
                crate::helper::test_filter(&[], &["/skip/"]),
                hook,
            )
            .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let expected = tree_order(&repository, &state).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 1, 1, 512));

            walked_with(walk.clone())
                .await
                .expect("the dry run succeeds");

            let handed_out = walk.handed_out();
            assert!(handed_out.iter().any(|path| path == "empty/"));
            let files = files_of(handed_out);
            assert_eq!(files.len(), FILLER_FILES + 11);
            assert_eq!(files, expected);
        })
        .await;
}

/// With several walkers, and writers held back until every file is posted within a limit that
/// holds them all, the collector-writer hands the files out in tree order whatever order the
/// walkers posted them in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_walkers_hand_out_held_files_in_tree_order() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-sorted-");
            let (hook, release, _) = file_infos_held_until_released(false);
            let repository = hooked_repository(
                temp.path(),
                crate::helper::test_filter(&[], &["/skip/"]),
                hook,
            )
            .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let expected = tree_order(&repository, &state).await;
            let ctx = clone_context(repository, state).await;
            let stats = ctx.stats.clone();
            let walk = TreeWalk::recording(ctx, limits(4, WalkerLimits::default().held, 1, 8));
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            tokio::time::timeout(FINISHES_WITHIN, async {
                while !stats.discovery.complete.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("every file is posted");
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            assert_eq!(files_of(walk.handed_out()), expected);
        })
        .await;
}

/// A write slot freed after the collector-writer was refused one, by a write that ended before
/// the collector-writer reaped it, is taken: the walk goes on though its only walker waits for
/// held-file permits that only hand-outs give back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slot_freed_before_its_write_is_reaped_is_taken() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-reap-");
            let (hook, _release, _) = file_infos_held_until_released(true);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            for file in 0..64 {
                stage(&repository, &state, &format!("d/f{file:02}"), empty_file()).await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 2, 1, 512));
            walk.reaps_after_refusal.store(true, Ordering::Relaxed);

            walked_with(walk.clone())
                .await
                .expect("the dry run succeeds");

            assert_eq!(files_of(walk.handed_out()).len(), 64);
        })
        .await;
}

/// The directories and files below `root`, sorted, a directory's ending in `/`, with the content
/// of each file.
fn tree_on_disk(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("list a cloned directory") {
            let path = entry.expect("a cloned entry").path();
            let relative = path
                .strip_prefix(root)
                .expect("below the root")
                .to_string_lossy()
                .replace('\\', "/");
            if relative.starts_with(".lore") {
                continue;
            }
            if path.is_dir() {
                found.push((format!("{relative}/"), Vec::new()));
                pending.push(path);
            } else {
                found.push((relative, std::fs::read(&path).expect("read a cloned file")));
            }
        }
    }
    found.sort();
    found
}

/// A file node whose `content` the store of `repository` holds.
async fn stored_file(repository: &Arc<RepositoryContext>, content: &[u8]) -> Node {
    store_fragment(
        repository,
        content,
        FragmentFlags::empty(),
        content.len() as u64,
    )
    .await;
    file_node(content)
}

/// Clones [`ordered_tree_filled`] with stored content, and files of their own content in `c/` and
/// `c/d/`, under the view `/skip/`, within `limits` where given, else through [`clone_in_path`].
/// Answers the tree written with each file's content, and whether the time recorded for each file
/// is the time the file holds.
async fn cloned(limits: Option<WalkerLimits>) -> (Vec<(String, Vec<u8>)>, bool) {
    let temp = TempDir::new("lore-clone-walkers-same-");
    let repository =
        working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &["/skip/"]))
            .await;
    let fill = stored_file(&repository, b"fill").await;
    let state = ordered_tree_filled(&repository, fill).await;
    for directory in ["c", "c/d", "c/e"] {
        stage(&repository, &state, directory, Node::new_zeroed()).await;
    }
    for (index, path) in ["c/one", "c/two", "c/d/three"].into_iter().enumerate() {
        let node = stored_file(&repository, format!("content {index}").as_bytes()).await;
        stage(&repository, &state, path, node).await;
    }
    let ctx = clone_context(repository.clone(), state).await;
    let operation = ctx.operation.clone();
    match limits {
        Some(limits) => walked(ctx, limits).await,
        None => clone_in_path(ctx).await,
    }
    .expect("cloning succeeds");

    let tree = tree_on_disk(temp.path());
    let mut times_recorded = true;
    for (path, _) in tree.iter().filter(|(path, _)| !path.ends_with('/')) {
        let path = relative_path(path);
        let held = operation
            .file_info(&path)
            .await
            .expect("describe a cloned file")
            .mtime();
        times_recorded &= state::file_modified_time(repository.clone(), &path).await == held;
    }
    (tree, times_recorded)
}

/// The tree [`cloned`] writes: every directory and file the view `/skip/` keeps, with its content,
/// sorted, a directory's ending in `/`. The empty directories stand for themselves, and the link
/// cloning gives up is left out.
fn cloned_tree() -> Vec<(String, Vec<u8>)> {
    let mut tree: Vec<(String, Vec<u8>)> =
        ["a/", "a/s/", "c/", "c/d/", "c/e/", "empty/", "fill/", "z/"]
            .into_iter()
            .chain(["a/f1", "a/f2", "a/f3", "a/s/g", "r0", "r1", "r2", "r3"])
            .chain(["z/x0", "z/x1", "z/x2"])
            .map(|path| (path.to_string(), Vec::new()))
            .collect();
    tree.extend((0..FILLER_FILES).map(|index| (format!("fill/f{index:04}"), b"fill".to_vec())));
    for (index, path) in ["c/one", "c/two", "c/d/three"].into_iter().enumerate() {
        tree.push((path.to_string(), format!("content {index}").into_bytes()));
    }
    tree.sort();
    tree
}

/// Cloning writes every directory and file the view keeps, with its content, and records the time
/// of each file, with the default walkers and with one or four, across a chain that leaves its node
/// block and comes back, an excluded subtree, empty directories and a link it gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_writes_each_kept_file_with_its_content_and_time_at_any_walker_count() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for limits in [None, Some(walkers(1)), Some(walkers(4))] {
                let (tree, times) = cloned(limits).await;
                assert_eq!(tree, cloned_tree(), "{limits:?}");
                assert!(times, "{limits:?} records each file's time");
            }
        })
        .await;
}

/// A walk whose writers are held back holds at most its limit of posted files that are not handed
/// out, its walkers waiting for permits, though one directory holds many times more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_holds_at_most_its_limit_of_files() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-held-");
            let (hook, release, _) = file_infos_held_until_released(false);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(4, 8, 1, 512));
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |counts| {
                counts.permit_waits.load(Ordering::Relaxed) > 0
            })
            .await;
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            let most_held = walk.counts().most_held.load(Ordering::Relaxed);
            assert!(most_held <= 8, "held {most_held} files");
        })
        .await;
}

/// A stop while every walker waits for held-file permits wakes them all, and the walk ends once
/// its started write ends, reporting the error it stopped with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_while_walkers_wait_for_permits_ends_the_clone() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-stop-");
            let (hook, release, _) = file_infos_held_until_released(false);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            for directory in 0..4 {
                stage(
                    &repository,
                    &state,
                    &format!("d{directory}"),
                    Node::new_zeroed(),
                )
                .await;
                for file in 0..64 {
                    stage(
                        &repository,
                        &state,
                        &format!("d{directory}/f{file:02}"),
                        empty_file(),
                    )
                    .await;
                }
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(4, 8, 1, 512));
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |counts| {
                counts.permit_waits.load(Ordering::Relaxed) >= 4
            })
            .await;
            walk.stop(Cancelled.into());
            release.send_replace(true);
            let error = tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the stopped walk ends")
                .expect("the walk's task")
                .expect_err("the walk reports its stop");

            assert!(error.is_cancelled(), "{error:?}");
        })
        .await;
}

/// A structural error in the middle of the walk stops it, and the walk reports it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_reports_a_structural_error() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-error-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let x2 = node_at(&repository, &state, "z/x2").await;
            let a = node_at(&repository, &state, "a").await;
            rewire(&repository, &state, x2, false, Some(a)).await;
            let held = Arc::strong_count(&repository);
            let ctx = clone_context(repository.clone(), state).await;

            let error = walked(ctx, walkers(4))
                .await
                .expect_err("the walk reaches a node of another directory");

            assert!(error.is_invalid_node_hierarchy(), "{error:?}");
            tokio::time::timeout(FINISHES_WITHIN, async {
                while Arc::strong_count(&repository) > held {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("every task of the walk ends");
        })
        .await;
}

/// Cloning reports the walk's error where the walk fails on a structural error and the writers
/// write every file they were handed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_reports_a_structural_error_its_writes_did_not_precede() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-precedence-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let x2 = node_at(&repository, &state, "z/x2").await;
            let a = node_at(&repository, &state, "a").await;
            rewire(&repository, &state, x2, false, Some(a)).await;
            let ctx = clone_context(repository, state).await;

            let error = clone_in_path(ctx)
                .await
                .expect_err("the walk reaches a node of another directory");

            assert!(error.is_invalid_node_hierarchy(), "{error:?}");
        })
        .await;
}

/// The walk creates each empty directory the view keeps, nested or not, and no directory the
/// view excludes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_creates_the_empty_directories_the_view_keeps() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-empty-");
            let repository = working_tree_repository_filtered(
                temp.path(),
                crate::helper::test_filter(&[], &["/skip/"]),
            )
            .await;
            let state = State::new();
            for directory in ["empty", "outer", "outer/inner", "skip", "skip/kept", "f"] {
                stage(&repository, &state, directory, Node::new_zeroed()).await;
            }
            stage(&repository, &state, "f/x", empty_file()).await;
            let ctx = clone_context(repository, state).await;

            walked(ctx, walkers(4)).await.expect("cloning succeeds");

            let listed: Vec<String> = tree_on_disk(temp.path())
                .into_iter()
                .map(|(path, _)| path)
                .collect();
            assert_eq!(listed, ["empty/", "f/", "f/x", "outer/", "outer/inner/"]);
        })
        .await;
}

/// A hand-out holding a small file at the first position, then `large`, each a large file of the
/// given size at its own later position.
fn handout_of(repository: &Arc<RepositoryContext>, large: &[u64]) -> Handout {
    let mut handout = Handout::default();
    handout.file(
        0,
        vec![Walked::File(walked_file(repository, "small"))],
        Vec::new(),
    );
    for (index, size) in large.iter().enumerate() {
        handout.file(
            index as u128 + 1,
            Vec::new(),
            vec![walked_large_file(
                repository,
                &format!("large{index}"),
                *size,
            )],
        );
    }
    handout
}

/// The path of what `picked` hands out, and the KiB a large file is charged.
fn picked_path(picked: Option<Picked>) -> (String, Option<usize>) {
    match picked {
        Some(Picked::Large(file, kib)) => (file.repository_path.to_string(), Some(kib)),
        Some(Picked::Group(Walked::File(file), ..)) => (file.repository_path.to_string(), None),
        Some(Picked::Group(Walked::Create(directory), ..)) => (format!("{directory}/"), None),
        None => (String::new(), None),
    }
}

/// A large file larger than the limit for large-file bytes is charged half the limit, and goes
/// out while nothing else is written.
#[tokio::test]
async fn a_large_file_over_the_byte_limit_is_charged_half_and_goes_out() {
    let temp = TempDir::new("lore-clone-walkers-large-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    assert_eq!(limits.large_kib, 8 * GIB_KIB);
    let mut handout = handout_of(&repository, &[20 << 30]);

    let picked = picked_path(handout.next(&limits, 0, 0, &WalkCounts::default()));

    assert_eq!(picked, ("large0".to_string(), Some(4 * GIB_KIB)));
}

/// While large files take half the write slots, a large file the hand-out has not reached waits to
/// go out ahead of its directory, and the next file handed out is a small one.
#[tokio::test]
async fn a_large_file_waits_to_go_out_ahead_while_large_files_hold_half_the_write_slots() {
    let temp = TempDir::new("lore-clone-walkers-slots-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    assert_eq!(limits.large_slots, limits.slots / 2);
    let counts = WalkCounts::default();
    let mut handout = handout_of(&repository, &[1 << 30]);

    let at_half = picked_path(handout.next(&limits, 0, limits.large_slots, &counts));
    let below_half = picked_path(handout.next(&limits, 0, limits.large_slots - 1, &counts));

    assert_eq!(at_half, ("small".to_string(), None));
    assert_eq!(below_half, ("large0".to_string(), Some(GIB_KIB)));
    assert_eq!(counts.held_by_large_slots.load(Ordering::Relaxed), 1);
}

/// A large file whose charge does not fit under the byte limit holds back a smaller large file
/// behind it while small files go out, and goes out first once enough charge is given back.
#[tokio::test]
async fn a_large_file_that_does_not_fit_holds_back_the_large_files_behind_it() {
    let temp = TempDir::new("lore-clone-walkers-fit-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    let counts = WalkCounts::default();
    let mut handout = handout_of(&repository, &[3 << 30, 1 << 30]);

    let held_back = picked_path(handout.next(&limits, 6 * GIB_KIB, 1, &counts));
    let first = picked_path(handout.next(&limits, 5 * GIB_KIB, 1, &counts));

    assert_eq!(held_back, ("small".to_string(), None));
    assert_eq!(first, ("large0".to_string(), Some(3 * GIB_KIB)));
    assert_eq!(counts.held_by_bytes.load(Ordering::Relaxed), 1);
    assert_eq!(handout.len(), 1);
}

/// With the large files charged past the byte limit and every large-file slot taken, a large file
/// goes out once the earliest group is at a later position, before that group's files, charged
/// its size.
#[tokio::test]
async fn a_large_file_goes_out_charged_past_the_limits_once_the_hand_out_reaches_it() {
    let temp = TempDir::new("lore-clone-walkers-reached-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    let counts = WalkCounts::default();
    let mut handout = handout_of(&repository, &[3 << 30]);
    handout.file(
        2,
        vec![Walked::File(walked_file(&repository, "later"))],
        Vec::new(),
    );

    let picked: Vec<_> = (0..3)
        .map(|_| {
            picked_path(handout.next(&limits, 2 * limits.large_kib, limits.large_slots, &counts))
        })
        .collect();

    assert_eq!(
        picked,
        [
            ("small".to_string(), None),
            ("large0".to_string(), Some(3 * GIB_KIB)),
            ("later".to_string(), None),
        ]
    );
    assert_eq!(counts.with_directory.load(Ordering::Relaxed), 1);
    assert!(handout.is_empty());
}

/// With the large files charged past the byte limit, a large file waits while no group is at or
/// after its position, and goes out charged its size once the walk posted everything.
#[tokio::test]
async fn a_large_file_goes_out_charged_past_the_limit_once_the_walk_posted_everything() {
    let temp = TempDir::new("lore-clone-walkers-posted-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    let counts = WalkCounts::default();
    let mut handout = handout_of(&repository, &[3 << 30]);
    let charged = 2 * limits.large_kib;

    let small = picked_path(handout.next(&limits, charged, 0, &counts));
    let waiting = picked_path(handout.next(&limits, charged, 0, &counts));
    handout.posted_all();
    let posted = picked_path(handout.next(&limits, charged, 0, &counts));

    assert_eq!(small, ("small".to_string(), None));
    assert_eq!(waiting, (String::new(), None));
    assert_eq!(posted, ("large0".to_string(), Some(3 * GIB_KIB)));
    assert_eq!(counts.with_directory.load(Ordering::Relaxed), 1);
}

/// A group handed out ahead of tree order does not let a large file at an earlier position go out
/// ahead of an earlier group still held; once no group is held, the large file goes out with its
/// directory.
#[tokio::test]
async fn a_group_handed_out_ahead_of_tree_order_does_not_reach_the_large_files_before_it() {
    let temp = TempDir::new("lore-clone-walkers-ahead-");
    let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
    let limits = WalkerLimits::default();
    let counts = WalkCounts::default();
    let charged = limits.large_kib;
    let mut handout = Handout::default();
    handout.file(
        10,
        vec![Walked::File(walked_file(&repository, "far"))],
        Vec::new(),
    );
    let far = picked_path(handout.next(&limits, charged, 0, &counts));
    handout.file(
        5,
        vec![Walked::File(walked_file(&repository, "near"))],
        Vec::new(),
    );
    handout.file(
        8,
        Vec::new(),
        vec![walked_large_file(&repository, "large", 1 << 30)],
    );

    let near = picked_path(handout.next(&limits, charged, 0, &counts));
    let large = picked_path(handout.next(&limits, charged, 0, &counts));

    assert_eq!(far, ("far".to_string(), None));
    assert_eq!(near, ("near".to_string(), None));
    assert_eq!(large, ("large".to_string(), Some(GIB_KIB)));
    assert_eq!(counts.with_directory.load(Ordering::Relaxed), 1);
    assert!(handout.is_empty());
}

/// Positions keep chain order across ranks, and the subtree of an entry stays between it and the
/// next entry of its chain, at every depth that fits.
#[test]
fn tree_positions_keep_chain_order_and_subtrees_between_siblings() {
    let mut parent = TreePosition::ROOT;
    for _ in 0..8 {
        for rank in 0..300 {
            let entry = parent.child(rank);
            let next = parent.child(rank + 1);
            assert!(parent.value() < entry.value() && entry.value() < next.value());
            for below in [0, 1, 7, 100] {
                let child = entry.child(below);
                assert!(entry.value() < child.value() && child.value() < next.value());
                assert!(child.child(3).value() < next.value());
            }
        }
        parent = parent.child(2);
    }
}

/// A position whose code does not fit sorts after its parent, after every sibling that fits and
/// the subtree of each, and every position below it shares it.
#[test]
fn a_full_position_sorts_after_its_parent_and_every_sibling_that_fits() {
    let mut parent = TreePosition::ROOT;
    while !parent.child(1).child(1_000).is_full() {
        parent = parent.child(1);
    }
    let parent = parent.child(1);
    let full = parent.child(1_000);
    assert!(full.is_full());
    assert!(full.value() > parent.value());
    let mut rank = 0;
    while !parent.child(rank).is_full() {
        let sibling = parent.child(rank);
        assert!(sibling.value() < full.value());
        if !sibling.child(0).is_full() {
            assert!(sibling.child(0).value() < full.value());
        }
        rank += 1;
    }
    assert_eq!(full.child(5), full);
    assert!(parent.child(rank).is_full());
}

/// Directories nested this deep hold positions too long to code: a 128-bit position holds the
/// 2-bit code of rank 0 at 64 levels.
const DEEPER_THAN_A_POSITION: usize = 72;

/// A walk counts the positions it marks full, of directories nested deeper than a position can
/// code, and writes every file below them, the files of the directories sharing a full position
/// handed out from one group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_files_below_full_positions_are_all_written() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-full-positions-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = State::new();
            let mut directory = String::new();
            let mut files = Vec::new();
            for depth in 0..DEEPER_THAN_A_POSITION {
                if !directory.is_empty() {
                    directory.push('/');
                }
                directory.push_str(&format!("d{depth}"));
                stage(&repository, &state, &directory, Node::new_zeroed()).await;
                if depth + 12 >= DEEPER_THAN_A_POSITION {
                    let file = format!("{directory}/f");
                    stage(&repository, &state, &file, empty_file()).await;
                    files.push(file);
                }
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, walkers(4));

            walked_with(walk.clone()).await.expect("cloning succeeds");

            assert!(walk.counts().full_positions.load(Ordering::Relaxed) > 0);
            let mut handed_out = files_of(walk.handed_out());
            handed_out.sort();
            files.sort();
            assert_eq!(handed_out, files);
        })
        .await;
}

/// A walk whose root fails to load marks discovery complete and answers the load's error,
/// handing nothing out.
#[tokio::test]
async fn a_walk_whose_root_fails_to_load_marks_discovery_complete() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-root-fails-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let ctx = clone_context(repository, state).await;
            let stats = ctx.stats.clone();
            let walk = TreeWalk::recording(ctx, walkers(4));
            walk.root_load_fails.store(true, Ordering::Relaxed);

            let error = walked_with(walk.clone())
                .await
                .expect_err("the root's load fails");

            assert!(error.is_internal(), "{error:?}");
            assert!(stats.discovery.complete.load(Ordering::Relaxed));
            assert!(walk.handed_out().is_empty());
        })
        .await;
}

/// An empty directory the view keeps, and a directory the view names whose entries it all leaves
/// out, are handed out to create at their places in their directory's chain, among the files
/// around them, with one walker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_are_handed_out_in_tree_order_among_the_files() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-creates-");
            let (hook, _release, _) = file_infos_held_until_released(true);
            let repository = hooked_repository(
                temp.path(),
                crate::helper::test_filter(&[], &["!/m/b/", "/m/b/*"]),
                hook,
            )
            .await;
            let state = State::new();
            stage(&repository, &state, "f0", empty_file()).await;
            stage(&repository, &state, "m", Node::new_zeroed()).await;
            stage(&repository, &state, "m/f1", empty_file()).await;
            for directory in ["m/e", "m/b"] {
                stage(&repository, &state, directory, Node::new_zeroed()).await;
            }
            for file in ["m/b/x.txt", "m/f2"] {
                stage(&repository, &state, file, empty_file()).await;
            }
            let m = node_at(&repository, &state, "m").await;
            let mut expected = vec!["f0".to_string()];
            let mut children =
                StateNodeChildrenWithNameIterator::new(state.clone(), repository.clone(), m)
                    .await
                    .expect("list m");
            while let Some((_, node, name)) = children.next().await.expect("an entry of m") {
                if node.is_file() {
                    expected.push(format!("m/{name}"));
                } else {
                    expected.push(format!("m/{name}/"));
                }
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 1, 1, 512));

            walked_with(walk.clone())
                .await
                .expect("the dry run succeeds");

            assert_eq!(walk.handed_out(), expected);
            assert_eq!(walk.counts().creates.load(Ordering::Relaxed), 2);
        })
        .await;
}

/// A create that fails is reported as the walk's failure, and the other files are still written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_create_is_reported_and_the_other_files_are_written() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-create-fails-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = State::new();
            for directory in ["empty", "f"] {
                stage(&repository, &state, directory, Node::new_zeroed()).await;
            }
            for file in ["f/x", "g"] {
                stage(&repository, &state, file, empty_file()).await;
            }
            std::fs::write(temp.path().join("empty"), b"").expect("block the create");
            let ctx = clone_context(repository, state).await;

            let error = walked(ctx, walkers(4)).await.expect_err("the create fails");

            assert!(error.is_internal(), "{error:?}");
            assert!(temp.path().join("f/x").is_file());
            assert!(temp.path().join("g").is_file());
        })
        .await;
}

/// A hook that holds each directory create until the sender is sent `true`.
fn directory_creates_held_until_released() -> (PathHook, watch::Sender<bool>) {
    let (release, receiver) = watch::channel(false);
    let hook: PathHook = Arc::new(move |call, _path| {
        let mut receiver = receiver.clone();
        Box::pin(async move {
            if call == PathCall::DirectoryCreate {
                receiver
                    .wait_for(|released| *released)
                    .await
                    .expect("the release is kept");
            }
        })
    });
    (hook, release)
}

/// A walker posting only creates takes a held-file permit for each, and waits for them while its
/// creates are held back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_walker_posting_only_creates_takes_their_permits() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-create-permits-");
            let (hook, release) = directory_creates_held_until_released();
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            for directory in 0..20 {
                stage(
                    &repository,
                    &state,
                    &format!("d/e{directory:02}"),
                    Node::new_zeroed(),
                )
                .await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 2, 1, 512));
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |counts| {
                counts.permit_waits.load(Ordering::Relaxed) > 0
            })
            .await;
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("cloning succeeds");

            assert!(walk.counts().most_held.load(Ordering::Relaxed) <= 2);
            assert_eq!(walk.counts().creates.load(Ordering::Relaxed), 20);
        })
        .await;
}

/// A walk whose writes each end before the next hand-out, so the collector-writer is never
/// refused a write slot, holds at most its write slots and one batch of write tasks, running or
/// ended, though it hands out many times more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_collector_holds_at_most_its_slots_and_a_batch_of_write_tasks() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-tasks-");
            let (hook, _release, _) = file_infos_held_until_released(true);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            for file in 0..400 {
                stage(&repository, &state, &format!("d/f{file:03}"), empty_file()).await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 1_000, 4, 16));
            walk.writes_end_before_each_hand_out
                .store(true, Ordering::Relaxed);

            walked_with(walk.clone())
                .await
                .expect("the dry run succeeds");

            assert_eq!(files_of(walk.handed_out()).len(), 400);
            let most_tasks = walk.counts().most_tasks.load(Ordering::Relaxed);
            assert!(most_tasks <= 4 + 16, "held {most_tasks} write tasks");
        })
        .await;
}

/// A state holding the directory `d` with `count` files of `size` bytes, `d/f000` onwards, whose
/// content no store holds.
async fn directory_of_files(
    repository: &Arc<RepositoryContext>,
    count: usize,
    size: u64,
) -> Arc<State> {
    let state = State::new();
    stage(repository, &state, "d", Node::new_zeroed()).await;
    for file in 0..count {
        let node = Node {
            size,
            ..empty_file()
        };
        stage(repository, &state, &format!("d/f{file:03}"), node).await;
    }
    state
}

/// A hook that answers the first `passed` file information calls and holds every later one until
/// the sender is sent `true`.
fn file_infos_after_the_first_held(passed: usize) -> (PathHook, watch::Sender<bool>) {
    let (release, receiver) = watch::channel(false);
    let answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook: PathHook = Arc::new(move |call, _path| {
        let mut receiver = receiver.clone();
        let held = call == PathCall::FileInfo && answered.fetch_add(1, Ordering::Relaxed) >= passed;
        Box::pin(async move {
            if held {
                receiver
                    .wait_for(|released| *released)
                    .await
                    .expect("the release is kept");
            }
        })
    });
    (hook, release)
}

/// While a directory of more files than a batch is walked, and its walker waits for held-file
/// permits, the totals hold at least the files done, and the bytes of the files counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_totals_hold_the_files_done_while_a_directory_is_walked() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-totals-");
            let (hook, release) = file_infos_after_the_first_held(8);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = directory_of_files(&repository, 64, 100).await;
            let ctx = clone_context(repository, state).await;
            let stats = ctx.stats.clone();
            let walk = TreeWalk::recording(ctx, limits(1, 8, 8, 8));
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |counts| {
                counts.permit_waits.load(Ordering::Relaxed) > 0
                    && stats.complete.file_complete.load(Ordering::Relaxed) >= 8
            })
            .await;
            let done = stats.complete.file_complete.load(Ordering::Relaxed);
            let total_files = stats.discovery.total_files.load(Ordering::Relaxed);
            let total_bytes = stats.discovery.total_bytes.load(Ordering::Relaxed);
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            assert!(
                total_files >= done,
                "{total_files} files counted, {done} done"
            );
            assert_eq!(total_bytes, 100 * total_files);
            assert_eq!(stats.discovery.total_files.load(Ordering::Relaxed), 64);
        })
        .await;
}

/// Two loads of one node block at once read it once, and answer the same block.
#[tokio::test]
async fn two_loads_of_one_block_at_once_read_it_once() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-load-once-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = directory_of_files(&repository, 4, 0).await;
            let tree = WalkTree::new(repository, state);
            tree.watches_loads.store(true, Ordering::Relaxed);

            let (first, second) = tokio::join!(tree.block(0), tree.block(0));

            let (first, second) = (first.expect("a load"), second.expect("a load"));
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(tree.loads.load(Ordering::Relaxed), 1);
        })
        .await;
}

/// A tree no test watches counts none of the loads of its blocks.
#[tokio::test]
async fn a_tree_no_test_watches_counts_no_load() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-unwatched-loads-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = directory_of_files(&repository, 4, 0).await;
            let tree = WalkTree::new(repository, state);

            tree.block(0).await.expect("a load");

            assert_eq!(tree.loads.load(Ordering::Relaxed), 0);
        })
        .await;
}

/// A hook that stops the walk `walk` holds, once set, with [`Cancelled`] at each file information
/// call.
fn stops_at_each_file_info() -> (
    PathHook,
    Arc<std::sync::OnceLock<std::sync::Weak<TreeWalk>>>,
) {
    let walk = Arc::new(std::sync::OnceLock::<std::sync::Weak<TreeWalk>>::new());
    let stopping = walk.clone();
    let hook: PathHook = Arc::new(move |call, _path| {
        if call == PathCall::FileInfo
            && let Some(walk) = stopping.get().and_then(std::sync::Weak::upgrade)
        {
            walk.stop(Cancelled.into());
        }
        Box::pin(async {})
    });
    (hook, walk)
}

/// A stop that lands while the collector-writer hands a group out, by the first write it handed
/// out, hands nothing more out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_a_hand_out_hands_nothing_more_out() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-stop-mid-turn-");
            let (hook, stopped) = stops_at_each_file_info();
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = directory_of_files(&repository, 64, 0).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 1_000, 4, 512));
            walk.writes_end_before_each_hand_out
                .store(true, Ordering::Relaxed);
            stopped
                .set(Arc::downgrade(&walk))
                .expect("set the walk once");

            let error = walked_with(walk.clone())
                .await
                .expect_err("the walk reports its stop");

            assert!(error.is_cancelled(), "{error:?}");
            assert_eq!(files_of(walk.handed_out()).len(), 1);
        })
        .await;
}

/// A walk made as a clone makes it keeps none of the paths it hands out; a recording walk of the
/// same tree keeps each.
#[tokio::test]
async fn only_a_recording_walk_keeps_the_paths_it_hands_out() {
    for recording in [false, true] {
        LORE_CONTEXT
            .scope(dry_run(), async {
                let temp = TempDir::new("lore-clone-walkers-recording-");
                let repository =
                    crate::repository::test_helpers::working_tree_repository(temp.path()).await;
                let state = State::new();
                stage(&repository, &state, "d", Node::new_zeroed()).await;
                for file in 0..3u8 {
                    let content: Vec<u8> = (0..1024u32).map(|index| index as u8 ^ file).collect();
                    let node =
                        crate::repository::test_helpers::stored_as_list(&repository, &content, 256)
                            .await;
                    stage(&repository, &state, &format!("d/f{file}"), node).await;
                }
                let ctx = clone_context(repository, state).await;
                let walk = if recording {
                    TreeWalk::recording(ctx, WalkerLimits::default())
                } else {
                    TreeWalk::new(ctx, WalkerLimits::default())
                };

                walked_with(walk.clone()).await.expect("the walk succeeds");

                let expected = if recording { 3 } else { 0 };
                assert_eq!(
                    files_of(walk.handed_out()).len(),
                    expected,
                    "recording: {recording}"
                );
            })
            .await;
    }
}

/// A write that fails with `Cancelled` stops the walk: with one write slot, the collector-writer
/// hands out no file after the first, whose write a cancel of the call stops between the fragments
/// of its content.
#[tokio::test]
async fn a_write_that_fails_as_cancelled_stops_the_walk() {
    let (walked, handed_out) = crate::repository::clone::cancelled_between_fragments(|| async {
        let temp = TempDir::new("lore-clone-walkers-cancelled-write-");
        let repository =
            crate::repository::test_helpers::working_tree_repository(temp.path()).await;
        apply_clone_settings(&repository, &CloneOptions::default());
        let state = State::new();
        stage(&repository, &state, "d", Node::new_zeroed()).await;
        for file in 0..3u8 {
            let content: Vec<u8> = (0..1024u32).map(|index| index as u8 ^ file).collect();
            let node =
                crate::repository::test_helpers::stored_as_list(&repository, &content, 256).await;
            stage(&repository, &state, &format!("d/f{file}"), node).await;
        }
        let ctx = clone_context(repository, state).await;
        let walk = TreeWalk::recording(ctx, limits(1, 1_000, 1, 512));
        (walked_with(walk.clone()).await, walk.handed_out())
    })
    .await;

    let error = walked.expect_err("the walk reports the cancel");
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(files_of(handed_out).len(), 1);
}

/// A dry walk stopped once at each place it checks, over a tree whose directory `fill/` spans node
/// blocks and that holds a link no remote serves, stops with `Cancelled`: it checks before each
/// directory a walker takes, where a chain crosses into another node block, in the link task and
/// before each hand-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_walk_at_each_of_its_checks() {
    let temp = TempDir::new("lore-clone-walkers-sweep-");
    let (repository, state) = LORE_CONTEXT
        .scope(dry_run(), async {
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            (repository, state)
        })
        .await;
    let walk = |cancellation: &lore_revision::runtime::Cancellation| {
        let (repository, state) = (repository.clone(), state.clone());
        LORE_CONTEXT.scope(
            crate::helper::cancellable_test_execution_with(
                LoreGlobalArgs {
                    dry_run: 1,
                    ..LoreGlobalArgs::default()
                },
                cancellation.clone(),
            ),
            async move { walked(clone_context(repository, state).await, walkers(4)).await },
        )
    };

    let counted = lore_revision::runtime::Cancellation::new();
    let counting = lore_base::cancellation::test_util::start_sweep(&counted, 0);
    let whole = walk(&counted).await;
    lore_base::cancellation::test_util::end_sweep(&counting);
    assert!(whole.is_ok(), "{whole:?}");
    let sites: std::collections::BTreeMap<String, &'static std::panic::Location<'static>> =
        counting
            .sites()
            .into_iter()
            .map(|site| (site.to_string(), site))
            .collect();
    assert_eq!(sites.len(), 4, "{sites:#?}");

    for (name, &site) in &sites {
        let cancellation = lore_revision::runtime::Cancellation::new();
        let sweep = lore_base::cancellation::test_util::start_sweep_at(&cancellation, site);
        let stopped = walk(&cancellation).await;
        lore_base::cancellation::test_util::end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "{name} is reached");
        assert!(
            stopped.as_ref().is_err_and(CloneError::is_cancelled),
            "stopped at {name}: {stopped:?}"
        );
    }
}

/// A walk of a tree holding only a link, whose call is cancelled at its second check, the link
/// task's, stops with `Cancelled` and resolves nothing: the first check is the walker's, before the
/// root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_task_of_a_cancelled_walk_resolves_nothing() {
    let cancellation = lore_revision::runtime::Cancellation::new();
    let execution = crate::helper::cancellable_test_execution_with(
        LoreGlobalArgs {
            dry_run: 1,
            ..LoreGlobalArgs::default()
        },
        cancellation.clone(),
    );
    LORE_CONTEXT
        .scope(execution, async {
            let temp = TempDir::new("lore-clone-walkers-cancelled-link-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = State::new();
            stage(&repository, &state, "link", unreachable_link()).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, walkers(1));
            let sweep = lore_base::cancellation::test_util::start_sweep(&cancellation, 2);

            let walked = walked_with(walk.clone()).await;
            lore_base::cancellation::test_util::end_sweep(&sweep);

            let error = walked.expect_err("the walk reports the cancel");
            assert!(error.is_cancelled(), "{error:?}");
            assert_eq!(walk.links_resolved.load(Ordering::Relaxed), 0);
            let stopped = sweep.stopped_at().expect("the sweep cancels the call");
            assert_eq!(
                sweep.sites().len(),
                2,
                "the walk checks before the root and in the link task, {:?}",
                sweep.sites()
            );
            assert!(
                stopped
                    .file()
                    .replace('\\', "/")
                    .ends_with("repository/clone/walkers.rs"),
                "{stopped}"
            );
        })
        .await;
}

/// A link task that starts once the walk stopped, on a structural error, resolves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_task_of_a_stopped_walk_resolves_nothing() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-stopped-link-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let x2 = node_at(&repository, &state, "z/x2").await;
            let a = node_at(&repository, &state, "a").await;
            rewire(&repository, &state, x2, false, Some(a)).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, walkers(4));
            walk.links_wait_for_stop.store(true, Ordering::Relaxed);

            let error = walked_with(walk.clone())
                .await
                .expect_err("the walk reaches a node of another directory");

            assert!(error.is_invalid_node_hierarchy(), "{error:?}");
            assert_eq!(walk.links_resolved.load(Ordering::Relaxed), 0);
        })
        .await;
}

/// A recording walk counts each link it begins to resolve, a link whose remote it can't reach
/// among them, and a walk made as a clone makes it counts none.
#[tokio::test]
async fn only_a_recording_walk_counts_the_links_it_resolves() {
    for recording in [false, true] {
        LORE_CONTEXT
            .scope(dry_run(), async {
                let temp = TempDir::new("lore-clone-walkers-counted-links-");
                let repository = working_tree_repository_filtered(
                    temp.path(),
                    crate::helper::test_filter(&[], &[]),
                )
                .await;
                let state = State::new();
                stage(&repository, &state, "link", unreachable_link()).await;
                let ctx = clone_context(repository, state).await;
                let walk = if recording {
                    TreeWalk::recording(ctx, walkers(1))
                } else {
                    TreeWalk::new(ctx, walkers(1))
                };

                walked_with(walk.clone()).await.expect("the walk succeeds");

                assert_eq!(
                    walk.links_resolved.load(Ordering::Relaxed),
                    usize::from(recording),
                    "recording: {recording}"
                );
            })
            .await;
    }
}

/// Dropping a walk's run part way, while its writes are held back, ends every task of the walk:
/// once the writes are released and every task ended, nothing more was handed out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_walks_run_ends_every_task_and_hands_nothing_more_out() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-dropped-");
            let (hook, release, _) = file_infos_held_until_released(false);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(4, 8, 1, 512));

            tokio::select! {
                _ = walk.run() => panic!("the walk ended with its writes held"),
                () = wait_for(walk.counts(), |counts| {
                    counts.permit_waits.load(Ordering::Relaxed) > 0
                }) => {}
            }
            let handed_out = walk.handed_out().len();
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, async {
                while Arc::strong_count(&walk) > 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("every task of the walk ends");

            assert_eq!(walk.handed_out().len(), handed_out);
        })
        .await;
}

/// A hook that holds the file information call of each path starting `held` until the sender is
/// sent `true`.
fn file_infos_of_held_until_released(held: &'static str) -> (PathHook, watch::Sender<bool>) {
    let (release, receiver) = watch::channel(false);
    let hook: PathHook = Arc::new(move |call, path| {
        let mut receiver = receiver.clone();
        let holds = call == PathCall::FileInfo && path.as_str().starts_with(held);
        Box::pin(async move {
            if holds {
                receiver
                    .wait_for(|released| *released)
                    .await
                    .expect("the release is kept");
            }
        })
    });
    (hook, release)
}

/// With one large-file write slot, bytes for two large files and the large writes held back, the
/// large files of a directory all go out with its small files, charged past the byte limit; once
/// the large writes are released, the walk ends and every charge and slot is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_files_go_out_with_their_directory_whatever_the_large_file_limits() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-large-lifecycle-");
            let (hook, release) = file_infos_of_held_until_released("d/big");
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            let size = 2 * LARGE_FILE_BYTES;
            for file in 0..4 {
                stage(
                    &repository,
                    &state,
                    &format!("d/big{file}"),
                    multi_fragment_file(size),
                )
                .await;
            }
            for file in 0..16 {
                stage(
                    &repository,
                    &state,
                    &format!("d/small{file:02}"),
                    empty_file(),
                )
                .await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(
                ctx,
                WalkerLimits {
                    large_kib: 2 * size.div_ceil(1024) as usize,
                    large_slots: 1,
                    ..limits(1, 1_000, 8, 512)
                },
            );
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });
            let large_of = |handed_out: &[String]| {
                handed_out
                    .iter()
                    .filter(|path| path.starts_with("d/big"))
                    .count()
            };

            wait_for(walk.counts(), |_| files_of(walk.handed_out()).len() == 20).await;
            let held_back = walk.handed_out();
            let charged_held_back = walk.large_charged.load(Ordering::Acquire);
            let running_held_back = walk.large_running.load(Ordering::Acquire);
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            assert_eq!(large_of(&held_back), 4, "{held_back:?}");
            assert_eq!(charged_held_back, 4 * size.div_ceil(1024) as usize);
            assert_eq!(running_held_back, 4);
            assert_eq!(walk.counts().with_directory.load(Ordering::Relaxed), 4);
            assert_eq!(files_of(walk.handed_out()).len(), 20);
            assert_eq!(walk.large_charged.load(Ordering::Acquire), 0);
            assert_eq!(walk.large_running.load(Ordering::Acquire), 0);
        })
        .await;
}

/// With one large-file write slot and the large writes held back, the large files of a directory
/// below the last group, which holds nothing else, go out with their directory once the walk
/// posted everything, while the first large write is still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_large_files_past_the_last_group_go_out_once_the_walk_posted_everything() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-posted-all-");
            let (hook, release) = file_infos_of_held_until_released("a/z/");
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            for directory in ["a", "a/z"] {
                stage(&repository, &state, directory, Node::new_zeroed()).await;
            }
            for file in ["a/s0", "a/s1", "a/s2"] {
                stage(&repository, &state, file, empty_file()).await;
            }
            for file in ["a/z/big0", "a/z/big1", "a/z/big2"] {
                stage(
                    &repository,
                    &state,
                    file,
                    multi_fragment_file(2 * LARGE_FILE_BYTES),
                )
                .await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(
                ctx,
                WalkerLimits {
                    large_slots: 1,
                    ..limits(1, 1_000, 8, 512)
                },
            );
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |_| files_of(walk.handed_out()).len() == 6).await;
            let with_directory = walk.counts().with_directory.load(Ordering::Relaxed);
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            assert!(with_directory >= 2, "{with_directory} with their directory");
        })
        .await;
}

/// With room to hold two files, one large-file write slot and the large writes held back, a
/// directory holding only large files leaves the walker waiting for held-file permits and the
/// collector-writer waiting for a large write to end, with one large file handed out; once the
/// large writes are released, each ending large write lets the next large file go out, and the
/// walk ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_ending_large_write_lets_the_next_large_file_go_out_while_the_walker_waits() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-large-wake-");
            let (hook, release) = file_infos_of_held_until_released("z/");
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "z", Node::new_zeroed()).await;
            for file in 0..5 {
                stage(
                    &repository,
                    &state,
                    &format!("z/big{file}"),
                    multi_fragment_file(2 * LARGE_FILE_BYTES),
                )
                .await;
            }
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(
                ctx,
                WalkerLimits {
                    large_slots: 1,
                    ..limits(1, 2, 8, 512)
                },
            );
            let running = lore_spawn!({
                let walk = walk.clone();
                async move { walk.run().await }
            });

            wait_for(walk.counts(), |counts| {
                counts.held_by_large_slots.load(Ordering::Relaxed) > 0
                    && counts.permit_waits.load(Ordering::Relaxed) > 0
            })
            .await;
            let held_back = files_of(walk.handed_out());
            release.send_replace(true);
            tokio::time::timeout(FINISHES_WITHIN, running)
                .await
                .expect("the walk finishes")
                .expect("the walk's task")
                .expect("the dry run succeeds");

            assert_eq!(held_back.len(), 1, "{held_back:?}");
            assert_eq!(files_of(walk.handed_out()).len(), 5);
        })
        .await;
}

/// A dry run hands a file of at most [`LARGE_FILE_BYTES`] out among its directory's files in tree
/// order, and holds a file past it apart from them as a large file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_file_past_the_large_file_size_goes_out_apart_from_its_directory() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-walkers-large-size-");
            let repository = working_tree_repository_filtered(temp.path(), Filter::default()).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            for file in ["d/a", "d/b", "d/c"] {
                stage(&repository, &state, file, empty_file()).await;
            }
            stage(
                &repository,
                &state,
                "d/at",
                multi_fragment_file(LARGE_FILE_BYTES),
            )
            .await;
            stage(
                &repository,
                &state,
                "d/past",
                multi_fragment_file(LARGE_FILE_BYTES + 1),
            )
            .await;
            let expected: Vec<String> = tree_order(&repository, &state)
                .await
                .into_iter()
                .filter(|path| path != "d/past")
                .collect();
            let ctx = clone_context(repository, state).await;
            let walk = TreeWalk::recording(ctx, limits(1, 1_000, 8, 512));

            walked_with(walk.clone())
                .await
                .expect("the dry run succeeds");

            let (large, grouped): (Vec<String>, Vec<String>) = files_of(walk.handed_out())
                .into_iter()
                .partition(|path| path == "d/past");
            assert_eq!(grouped, expected);
            assert_eq!(large, ["d/past"]);
            assert_eq!(walk.counts().most_large.load(Ordering::Relaxed), 1);
        })
        .await;
}

/// A walk whose write fails on missing content, and which then stops on a structural
/// error, reports the write's failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_failure_is_reported_ahead_of_the_walks_error() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-write-first-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = ordered_tree_filled(&repository, empty_file()).await;
            stage(
                &repository,
                &state,
                "missing",
                file_node(b"no store holds this"),
            )
            .await;
            let x2 = node_at(&repository, &state, "z/x2").await;
            let a = node_at(&repository, &state, "a").await;
            rewire(&repository, &state, x2, false, Some(a)).await;
            let ctx = clone_context(repository, state).await;

            let error = walked(ctx, limits(1, 1, 1, 512))
                .await
                .expect_err("the write and the walk fail");

            assert!(
                caused_by::<AddressNotFound>(&error),
                "the walk reported {error:?} rather than the write's failure"
            );
        })
        .await;
}

/// The node block and the node whose skipped name [`record_skipped_name`] watches for.
static SKIPPED_NAME_OF: Mutex<Option<(Arc<NodeBlock>, NodeID)>> = Mutex::new(None);

/// Warnings of the watched node's skipped name logged while a guard of its block was held.
static SKIPPED_UNDER_GUARD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Warnings of the watched node's skipped name logged with no guard of its block held.
static SKIPPED_FREE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts a skipped name of the node [`SKIPPED_NAME_OF`] holds, passed as its warning is logged,
/// by whether a guard of its block was held then.
fn record_skipped_name(node: NodeID) {
    let watched = SKIPPED_NAME_OF.lock().expect("the watched node");
    if let Some((block, watched_node)) = &*watched
        && *watched_node == node
    {
        let count = if block.is_locked_for_tests() {
            &SKIPPED_UNDER_GUARD
        } else {
            &SKIPPED_FREE
        };
        count.fetch_add(1, Ordering::Relaxed);
    }
}

/// A walker logs the warning for a node whose name the read path refuses once it released the
/// guard of the node's block, and skips the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_name_is_logged_once_the_blocks_guard_is_released() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-walkers-refused-name-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            for file in ["d/kept", "d/refused"] {
                stage(&repository, &state, file, empty_file()).await;
            }
            let refused = node_at(&repository, &state, "d/refused").await;
            let block_index = NodeBlock::index(refused);
            let block = state
                .block_with_nametable(repository.clone(), block_index)
                .await
                .expect("the block reads back");
            {
                let mut writer = block.write_for_tests();
                let node = writer.node(Node::index(refused));
                let (offset, length) = (node.name_offset, node.name_length);
                node.name_hash = hash_string(".urc");
                let (offset, length) = writer
                    .node_name_store_unchecked(b".urc", offset, length)
                    .expect("the unchecked store takes the name");
                let node = writer.node(Node::index(refused));
                node.name_offset = offset;
                node.name_length = length;
                writer.mark_dirty();
            }
            state.block_modified_for_tests(block.clone(), block_index);
            let ctx = clone_context(repository, state).await;

            *SKIPPED_NAME_OF.lock().expect("the watched node") = Some((block, refused));
            lore_revision::node::skipped_names::watch(Some(record_skipped_name));
            let result = walked(ctx, walkers(1)).await;
            lore_revision::node::skipped_names::watch(None);
            *SKIPPED_NAME_OF.lock().expect("the watched node") = None;

            result.expect("cloning succeeds");
            assert_eq!(SKIPPED_UNDER_GUARD.load(Ordering::Relaxed), 0);
            assert_eq!(SKIPPED_FREE.load(Ordering::Relaxed), 1);
            assert!(temp.path().join("d/kept").is_file());
            assert!(!temp.path().join("d/.urc").exists());
        })
        .await;
}

/// A directory whose entries break off past a file whose write has started answers the failure
/// once that write has ended: the walk of `d/`, whose file `d/a` links on to a node the directory
/// does not hold, fails for the hierarchy, and the write of `d/a`, held at its file information
/// until the walk has failed, completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_whose_entries_break_off_answers_once_its_writes_have_ended() {
    LORE_CONTEXT
        .scope(dry_run(), async {
            let temp = TempDir::new("lore-clone-node-broken-entries-");
            let (hook, release, held) = file_infos_held_until_released(false);
            let repository =
                hooked_repository(temp.path(), crate::helper::test_filter(&[], &[]), hook).await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            stage(&repository, &state, "d/a", empty_file()).await;
            let [directory, file] = [
                node_at(&repository, &state, "d").await,
                node_at(&repository, &state, "d/a").await,
            ];
            rewire(&repository, &state, file, false, Some(file + 64)).await;
            let ctx = clone_context(repository.clone(), state).await;
            let stats = ctx.stats.clone();
            let storage = Arc::new(lore_transport::StorageSession::pending(
                std::future::pending,
            ));
            let path = relative_path("d");
            let states = repository.filter.exclusion_states(&path);

            let cloning = lore_spawn!(clone_node(ctx, storage, path, directory, states));
            tokio::time::timeout(FINISHES_WITHIN, async {
                while held.lock().expect("the held paths").is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the write of d/a starts");
            release.send_replace(true);
            let cloned = tokio::time::timeout(FINISHES_WITHIN, cloning)
                .await
                .expect("the walk ends")
                .expect("the walk's task ends");

            assert!(
                cloned
                    .as_ref()
                    .is_err_and(|error| error.is_invalid_node_hierarchy())
                    && stats.complete.file_complete.load(Ordering::Relaxed) == 1,
                "{cloned:?}, {} files complete",
                stats.complete.file_complete.load(Ordering::Relaxed)
            );
        })
        .await;
}

/// A directory whose entries break off past an entry that failed answers the failure of the walk:
/// the create of the empty `d/e` fails, and the walk then finds the entry `d/e` links on to missing
/// from the directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_whose_entries_break_off_past_a_failed_entry_answers_the_break() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-node-broken-past-failure-");
            let provider = Arc::new(TestFilesystemProvider::failing_writes());
            let creates = provider.directory_creates.clone();
            let repository = working_tree_repository_over(
                temp.path(),
                crate::helper::test_filter(&[], &[]),
                Some(provider),
            )
            .await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            stage(&repository, &state, "d/e", Node::new_zeroed()).await;
            let [directory, empty] = [
                node_at(&repository, &state, "d").await,
                node_at(&repository, &state, "d/e").await,
            ];
            rewire(&repository, &state, empty, false, Some(empty + 64)).await;
            let ctx = clone_context(repository.clone(), state).await;
            let storage = Arc::new(lore_transport::StorageSession::pending(
                std::future::pending,
            ));
            let path = relative_path("d");
            let states = repository.filter.exclusion_states(&path);

            let cloned = tokio::time::timeout(
                FINISHES_WITHIN,
                clone_node(ctx, storage, path, directory, states),
            )
            .await
            .expect("the walk ends");

            assert!(
                cloned
                    .as_ref()
                    .is_err_and(|error| error.is_invalid_node_hierarchy())
                    && creates.load(Ordering::Relaxed) == 1,
                "{cloned:?}, {} directory creates",
                creates.load(Ordering::Relaxed)
            );
        })
        .await;
}

/// A directory cloned in a cancelled call answers `Cancelled` and starts the write of none of its
/// files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_cloned_in_a_cancelled_call_starts_no_write() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-node-cancelled-");
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = directory_of_files(&repository, 2, 0).await;
            let directory = node_at(&repository, &state, "d").await;
            let ctx = clone_context(repository.clone(), state).await;
            let stats = ctx.stats.clone();
            let storage = Arc::new(lore_transport::StorageSession::pending(
                std::future::pending,
            ));
            let path = relative_path("d");
            let states = repository.filter.exclusion_states(&path);
            let call = lore_revision::runtime::Cancellation::new();
            call.cancel();

            let cloned = LORE_CONTEXT
                .scope(
                    crate::helper::cancellable_test_execution(call),
                    clone_node(ctx, storage, path, directory, states),
                )
                .await;

            assert!(
                cloned.as_ref().is_err_and(CloneError::is_cancelled)
                    && stats.complete.file_count.load(Ordering::Relaxed) == 0,
                "{cloned:?}, {} writes started",
                stats.complete.file_count.load(Ordering::Relaxed)
            );
        })
        .await;
}

/// A directory whose subdirectory, cloned by a task of its own, answers `Cancelled` answers
/// `Cancelled` and logs no warning: the cancel at the second check of the call stops cloning `d/s`,
/// which the walk of `d` spawned, before it writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_whose_subdirectory_is_cancelled_logs_no_warning() {
    let temp = TempDir::new("lore-clone-node-cancelled-below-");
    let (ctx, directory, states) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository =
                working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], &[]))
                    .await;
            let state = State::new();
            stage(&repository, &state, "d", Node::new_zeroed()).await;
            stage(&repository, &state, "d/s", Node::new_zeroed()).await;
            stage(&repository, &state, "d/s/a", empty_file()).await;
            let directory = node_at(&repository, &state, "d").await;
            let states = repository.filter.exclusion_states(&relative_path("d"));
            (clone_context(repository, state).await, directory, states)
        })
        .await;
    let storage = Arc::new(lore_transport::StorageSession::pending(
        std::future::pending,
    ));
    let call = lore_revision::runtime::Cancellation::new();
    let sweep = lore_base::cancellation::test_util::start_sweep(&call, 2);

    let (cloned, warnings) = crate::helper::warned_in_call(
        call,
        clone_node(ctx, storage, relative_path("d"), directory, states),
    )
    .await;
    lore_base::cancellation::test_util::end_sweep(&sweep);

    assert!(
        cloned.as_ref().is_err_and(CloneError::is_cancelled)
            && sweep.stopped_at().is_some()
            && warnings.is_empty(),
        "{cloned:?}, {warnings:?}"
    );
}
