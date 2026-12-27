// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixture setup builds and permissions files directly rather than through the driver: what these
// tests exercise is how clone reacts to a filesystem in a given state, not how that state is
// reached.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use lore_base::error::AddressNotFound;
use lore_base::error::BranchNotFound;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterMode;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::fs::filesystem_provider::test_util::PathCall;
use lore_revision::fs::filesystem_provider::test_util::PathHook;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::instance::InstanceId;
use lore_revision::instance::instance_key;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::SALT_LORE;
use lore_revision::repository::SharedStoreToUseConfig;
use lore_revision::repository::clone::*;
use lore_revision::repository::prefetch::StopWhen;
use lore_revision::stage::stage_single_node;
use lore_revision::state::State;
use lore_revision::test_util::DiscoveryStep;
use lore_revision::test_util::step_discovery;
use lore_revision::util::path::RelativePath;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::WriteOptions;
use lore_storage::hash::hash_string;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_storage::test_util::answered;
use lore_storage::test_util::fail_packfile_syncs;
use lore_storage::test_util::packfile_sync_failures_left;
use zerocopy::FromZeros;

use crate::branch::null_repository;
use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_execution_with;
use crate::fs::prefetch::read_anew;
use crate::fs::swfs::listing_fixture::Held;
use crate::fs::swfs::listing_fixture::in_context;
use crate::fs::swfs::listing_fixture::revision_state;
use crate::fs::swfs::listing_fixture::stored;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::default_repository_creation_args;
use crate::immutable::serving::Serving;
use crate::immutable::serving::ServingStorage;
use crate::immutable::serving::serving_remote;
use crate::immutable::serving::until;
use crate::instance::registry_tests::store_registration_key;
use crate::repository::flush_tests::context_with_unflushed_writes;
use crate::repository::flush_tests::disk_stores;
use crate::repository::flush_tests::load_from_disk;
use crate::repository::test_helpers::caused_by;
use crate::repository::test_helpers::file_node;
use crate::repository::test_helpers::stored_as_list;
use crate::repository::test_helpers::working_tree_repository;
use crate::repository::test_helpers::working_tree_repository_filtered;
use crate::repository::test_helpers::working_tree_repository_over;

async fn create_operation() -> (TempDir, Arc<InstanceWriteOperationImpl>) {
    let temp = TempDir::new("lore-clone-temp-path-");
    let os_filesystem = OsFilesystem::new(temp.path());
    let operation = <OsFilesystem as FilesystemProvider>::begin_operation(&os_filesystem)
        .await
        .expect("Starting test operation");
    (temp, operation)
}

fn relative_path(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("Relative path")
}

/// Where `path` is under the root the test operation was opened on, for the fixtures that
/// build filesystem state directly rather than through it.
fn on_disk(temp: &TempDir, path: &RelativePath) -> std::path::PathBuf {
    temp.path().join(path.as_str())
}

#[tokio::test]
async fn ensure_directory_creates_missing_ancestors() {
    let (temp, operation) = create_operation().await;
    let file = relative_path("nested/deeper/file.txt");
    let stats = CloneStats::default();

    ensure_directory(&file.parent_path(), &operation, &stats, false)
        .await
        .expect("missing parent should be created");

    assert!(on_disk(&temp, &file.parent_path()).is_dir());
}

/// The clone root already exists and is not ours to create: files at the top of the tree
/// take it as their parent, so this must not fail the clone.
#[tokio::test]
async fn ensure_directory_accepts_existing_parent() {
    let (_temp, operation) = create_operation().await;
    let file = relative_path("file.txt");
    let stats = CloneStats::default();

    ensure_directory(&file.parent_path(), &operation, &stats, false)
        .await
        .expect("existing parent should not fail");
}

#[tokio::test]
async fn ensure_directory_caches_parent_once_per_path() {
    let (_temp, operation) = create_operation().await;
    let stats = CloneStats::default();
    let first = relative_path("dir/a.txt");
    let second = relative_path("dir/b.txt");

    ensure_directory(&first.parent_path(), &operation, &stats, false)
        .await
        .expect("first file should create the parent");
    ensure_directory(&second.parent_path(), &operation, &stats, false)
        .await
        .expect("sibling should hit the cache");

    assert_eq!(stats.created_parents.len(), 1);
}

/// Tolerating an existing parent must not extend to tolerating a real failure: a file
/// sitting where the parent directory belongs still has to abort the clone.
#[tokio::test]
async fn ensure_directory_rejects_parent_that_is_a_file() {
    let (temp, operation) = create_operation().await;
    let blocker = relative_path("blocker");
    tokio::fs::File::create(on_disk(&temp, &blocker))
        .await
        .expect("create blocker file");
    let stats = CloneStats::default();

    let err = ensure_directory(&blocker, &operation, &stats, false)
        .await
        .expect_err("a file where the parent belongs must fail");

    assert!(err.to_string().contains("Failed to create directory"));
    assert!(stats.created_parents.is_empty());
}

/// A parent that genuinely cannot be created still has to abort the clone. Root can write the
/// read-only directory that stands in for one, so the test returns early as root.
#[cfg(unix)]
#[tokio::test]
async fn ensure_directory_rejects_uncreatable_parent() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (temp, operation) = create_operation().await;
    let locked = relative_path("locked");
    tokio::fs::create_dir(on_disk(&temp, &locked))
        .await
        .expect("create locked dir");
    tokio::fs::set_permissions(
        on_disk(&temp, &locked),
        std::fs::Permissions::from_mode(0o500),
    )
    .await
    .expect("drop write permission");
    let stats = CloneStats::default();

    let result = ensure_directory(&locked.join("child"), &operation, &stats, false).await;

    // Restore write permission first so the temp dir can be cleaned up.
    tokio::fs::set_permissions(
        on_disk(&temp, &locked),
        std::fs::Permissions::from_mode(0o700),
    )
    .await
    .expect("restore write permission");
    let err = result.expect_err("uncreatable parent must fail");
    assert!(err.to_string().contains("Failed to create directory"));
    assert!(stats.created_parents.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn adversarial_dangling_symlink_parent() {
    let (temp, operation) = create_operation().await;
    let link = relative_path("link");
    std::os::unix::fs::symlink(temp.path().join("nowhere"), on_disk(&temp, &link))
        .expect("create dangling symlink");
    let stats = CloneStats::default();

    let result = ensure_directory(&link, &operation, &stats, false).await;

    assert!(result.is_err(), "a dangling symlink is not a usable parent");
}

#[cfg(unix)]
#[tokio::test]
async fn adversarial_symlink_to_file_parent() {
    let (temp, operation) = create_operation().await;
    let target = relative_path("target");
    tokio::fs::File::create(on_disk(&temp, &target))
        .await
        .expect("create target file");
    let link = relative_path("link");
    std::os::unix::fs::symlink(on_disk(&temp, &target), on_disk(&temp, &link))
        .expect("create symlink");
    let stats = CloneStats::default();

    let result = ensure_directory(&link, &operation, &stats, false).await;

    assert!(
        result.is_err(),
        "a symlink to a file is not a usable parent"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn adversarial_symlink_to_directory_parent() {
    let (temp, operation) = create_operation().await;
    let target = relative_path("target");
    tokio::fs::create_dir(on_disk(&temp, &target))
        .await
        .expect("create target dir");
    let link = relative_path("link");
    std::os::unix::fs::symlink(on_disk(&temp, &target), on_disk(&temp, &link))
        .expect("create symlink");
    let stats = CloneStats::default();

    ensure_directory(&link, &operation, &stats, false)
        .await
        .expect("a symlink to a directory is a usable parent");
}

#[tokio::test]
async fn adversarial_parent_nested_under_a_file() {
    let (temp, operation) = create_operation().await;
    let blocker = relative_path("blocker");
    tokio::fs::File::create(on_disk(&temp, &blocker))
        .await
        .expect("create blocker file");
    let stats = CloneStats::default();

    let result = ensure_directory(&blocker.join("deep"), &operation, &stats, false).await;

    assert!(result.is_err(), "a file cannot contain a directory");
}

#[tokio::test]
async fn adversarial_paths_without_a_usable_parent() {
    let (_temp, operation) = create_operation().await;
    let stats = CloneStats::default();

    // Filesystem root: no parent to create.
    ensure_directory(&relative_path("/"), &operation, &stats, false)
        .await
        .expect("root must be a no-op");
    // Bare relative name: parent is the empty path.
    ensure_directory(
        &relative_path("file.txt").parent_path(),
        &operation,
        &stats,
        false,
    )
    .await
    .expect("a bare relative name must be a no-op");
    // Empty path.
    ensure_directory(&RelativePath::new(), &operation, &stats, false)
        .await
        .expect("empty path must be a no-op");
}

/// A dry run creates nothing, and records each directory and ancestor once, so a directory two
/// calls share is listed once.
#[tokio::test]
async fn ensure_directory_in_a_dry_run_creates_nothing_and_records_each_directory_once() {
    let (temp, operation) = create_operation().await;
    let stats = CloneStats::default();

    for directory in ["a/b/c", "a/b/d", "a/b"] {
        ensure_directory(&relative_path(directory), &operation, &stats, true)
            .await
            .expect("a dry run fails nothing");
    }

    assert!(!on_disk(&temp, &relative_path("a")).exists());
    assert_eq!(
        stats.created_parents.len(),
        4,
        "a, a/b, a/b/c and a/b/d are each listed once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adversarial_concurrent_calls_same_parent() {
    let (temp, operation) = create_operation().await;
    let stats = Arc::new(CloneStats::default());
    let parent = relative_path("shared/nested");

    let mut tasks = Vec::new();
    for index in 0..16 {
        let operation = operation.clone();
        let stats = stats.clone();
        let file = parent.join(format!("file-{index}.txt"));
        tasks.push(lore_spawn!(async move {
            ensure_directory(&file.parent_path(), &operation, &stats, false).await
        }));
    }
    for task in tasks {
        task.await
            .expect("task must not panic")
            .expect("concurrent creation of the same parent must not fail");
    }

    assert!(on_disk(&temp, &parent).is_dir());
    assert_eq!(stats.created_parents.len(), 1);
}

/// A hook that holds each create of a directory at a path `holds` answers true for until the
/// sender is sent `true`, and lets every other call through. The receiver reads how many of those
/// creates the hook has reached, each counted before the hook waits for the release.
fn directory_creates_held_until_released(
    holds: impl Fn(&RelativePath) -> bool + Send + Sync + 'static,
) -> (
    PathHook,
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Receiver<usize>,
) {
    let (release, released) = tokio::sync::watch::channel(false);
    let (held, held_creates) = tokio::sync::watch::channel(0);
    let hook: PathHook = Arc::new(move |call, path| {
        let mut released = released.clone();
        let held = held.clone();
        let holding = call == PathCall::DirectoryCreate && holds(path);
        Box::pin(async move {
            if holding {
                held.send_modify(|count| *count += 1);
                released
                    .wait_for(|released| *released)
                    .await
                    .expect("the release is kept");
            }
        })
    });
    (hook, release, held_creates)
}

/// Files of one new directory whose writers start together create it with one call, and a create
/// that fails fails each of them. The writers are polled until the hook holds the create, which
/// must be the only one held, so each writer starts before the create finishes.
#[tokio::test]
async fn concurrent_files_of_a_new_directory_share_its_create() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for blocked in [false, true] {
                let temp = TempDir::new("lore-clone-shared-create-");
                let (hook, release, mut held_creates) =
                    directory_creates_held_until_released(|_| true);
                let provider = TestFilesystemProvider::reading(temp.path()).with_path_hook(hook);
                let creates = provider.directory_creates.clone();
                let operation = provider
                    .begin_operation()
                    .await
                    .expect("Starting test operation");
                if blocked {
                    std::fs::write(temp.path().join("shared"), b"").expect("block the directory");
                }
                let stats = CloneStats::default();
                let directory = relative_path("shared/nested");

                let mut writers = std::pin::pin!(futures::future::join_all(
                    (0..8).map(|_| ensure_directory(&directory, &operation, &stats, false)),
                ));
                let held = tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::select! {
                        held = held_creates.wait_for(|count| *count > 0) => {
                            held.is_ok()
                        }
                        _ = writers.as_mut() => false,
                    }
                })
                .await;
                assert_eq!(held, Ok(true), "blocked {blocked}: the hook holds a create");
                assert_eq!(*held_creates.borrow(), 1, "blocked {blocked}");
                release.send_replace(true);
                let results = writers.await;

                assert_eq!(creates.load(Ordering::Relaxed), 1, "blocked {blocked}");
                assert!(
                    results.iter().all(|result| result.is_err() == blocked),
                    "blocked {blocked}: {results:?}"
                );
                assert!(stats.creating_parents.is_empty());
            }
        })
        .await;
}

/// A node with neither the file nor the link flag, which makes it a directory, and no children. A
/// `stop` that never answers true.
fn never() -> StopWhen {
    Arc::new(|| false)
}

fn empty_directory_node() -> Node {
    Node::new_zeroed()
}

/// A state holding at its root `count` empty directories and as many files whose content no store
/// holds, named so that directories and files alternate in any order of names. The walk hands out
/// each empty directory to create among the files, so it goes on walking and writing while
/// writing the files fails.
async fn state_of_unwritable_files(
    repository: &Arc<RepositoryContext>,
    count: usize,
) -> Arc<State> {
    let state = State::new();
    for index in 0..count {
        let entries = [
            (format!("{index:04}-directory"), empty_directory_node()),
            (
                format!("{index:04}-file"),
                file_node(index.to_string().as_bytes()),
            ),
        ];
        for (name, node) in entries {
            stage_single_node(
                repository.clone(),
                state.clone(),
                relative_path(&name),
                node,
                Arc::default(),
                None,
                FilterMode::Full,
            )
            .await
            .expect("stage the node");
        }
    }
    state
}

/// Cloning with unavailable content reports the missing address even when the walk spans many
/// blocks and more files than a walker posts at once.
#[tokio::test]
async fn a_clone_reports_missing_content_across_many_blocks() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-unwritable-files-");
            let repository = working_tree_repository(temp.path()).await;
            let state = state_of_unwritable_files(&repository, 2_000).await;
            let ctx = CloneContext {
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
            };

            let error = clone_in_path(ctx)
                .await
                .expect_err("no file can be written");

            assert!(
                caused_by::<AddressNotFound>(&error),
                "the clone reported {error:?} rather than the content it could not fetch"
            );
        })
        .await;
}

/// Cloning with a root file the revision does not hold reports the file as not found, and marks
/// discovery complete.
#[tokio::test]
async fn a_clone_reports_a_missing_root_file_as_not_found() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-missing-root-file-");
            let repository = working_tree_repository(temp.path()).await;
            let stats = Arc::<CloneStats>::default();
            let ctx = CloneContext {
                operation: repository
                    .file_system()
                    .begin_operation()
                    .await
                    .expect("Starting test operation"),
                repository,
                state: State::new(),
                options: Arc::new(CloneOptions {
                    root_files: vec!["missing.txt".to_string()],
                    ..Default::default()
                }),
                stats: stats.clone(),
                modified_times: Arc::default(),
            };

            let error = clone_in_path(ctx)
                .await
                .expect_err("the root file is missing");

            assert!(error.is_file_not_found(), "{error:?}");
            assert!(stats.discovery.complete.load(Ordering::Relaxed));
        })
        .await;
}

/// The work channel of cloning with root files stays open until discovery is marked complete:
/// parked after its walk and before it marks itself complete, discovery still holds the
/// channel's sender.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_file_discovery_is_complete_before_its_work_channel_closes() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-root-files-complete-");
            let repository = working_tree_repository(temp.path()).await;
            let state = State::new();
            stage_single_node(
                repository.clone(),
                state.clone(),
                relative_path("root.txt"),
                file_node(b"root"),
                Arc::default(),
                None,
                FilterMode::Full,
            )
            .await
            .expect("stage the root file");
            let ctx = CloneContext {
                operation: repository
                    .file_system()
                    .begin_operation()
                    .await
                    .expect("Starting test operation"),
                repository,
                state,
                options: Arc::new(CloneOptions {
                    root_files: vec!["root.txt".to_string()],
                    ..Default::default()
                }),
                stats: Arc::default(),
                modified_times: Arc::default(),
            };
            let stats = ctx.stats.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<CloneWorkItem>(4);
            let (reached_tx, mut reached) = tokio::sync::mpsc::unbounded_channel();
            let resume = Arc::new(tokio::sync::Notify::new());
            let discovery =
                step_discovery(reached_tx, resume.clone(), discover_dependencies(ctx, tx));
            let check = async {
                let step = reached.recv().await;
                let open_while_parked = !rx.is_closed();
                let complete_while_parked = stats.discovery.complete.load(Ordering::Relaxed);
                resume.notify_one();
                let mut received = 0;
                while rx.recv().await.is_some() {
                    received += 1;
                }
                (step, open_while_parked, complete_while_parked, received)
            };

            let (walked, (step, open_while_parked, complete_while_parked, received)) =
                tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::join!(discovery, check)
                })
                .await
                .expect("discovery finishes");

            walked.expect("discovery succeeds");
            assert_eq!(step, Some(DiscoveryStep::Walked));
            assert!(!complete_while_parked);
            assert!(
                open_while_parked,
                "the channel closed before discovery was complete"
            );
            assert_eq!(received, 1);
            assert!(stats.discovery.complete.load(Ordering::Relaxed));
        })
        .await;
}

/// How many checks of the calls `sweep` counts the clone's own code made.
fn checks_in_clone(sweep: &lore_base::cancellation::test_util::Sweep) -> usize {
    sweep
        .sites()
        .iter()
        .filter(|site| {
            site.file()
                .replace('\\', "/")
                .ends_with("repository/clone.rs")
        })
        .count()
}

/// A state holding the root files `r1` and `r2`, in different node blocks, and the files
/// `da/d1` and `db/d2`, with `r1` depending on `da/d1` and `r2` on `db/d2`.
async fn state_of_two_dependent_roots(repository: &Arc<RepositoryContext>) -> Arc<State> {
    let state = State::new();
    let fillers = (0..BLOCK_NODE_COUNT).map(|index| (format!("f{index:04}"), file_node(b"f")));
    let entries = std::iter::once(("r1".to_string(), file_node(b"r1")))
        .chain(fillers)
        .chain([
            ("r2".to_string(), file_node(b"r2")),
            ("da".to_string(), empty_directory_node()),
            ("da/d1".to_string(), file_node(b"d1")),
            ("db".to_string(), empty_directory_node()),
            ("db/d2".to_string(), file_node(b"d2")),
        ]);
    for (name, node) in entries {
        stage_single_node(
            repository.clone(),
            state.clone(),
            relative_path(&name),
            node,
            Arc::default(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("stage the node");
    }
    let node_of = async |path: &str| {
        state
            .locate_node(repository.clone(), path)
            .await
            .expect("locate the node")
            .into_own_node()
            .expect("the node is the tree's own")
    };
    for (file, dependency) in [("r1", "da/d1"), ("r2", "db/d2")] {
        let mut data = lore_revision::dependency::DependencyData::new();
        data.add(node_of(dependency).await, &[]);
        lore_revision::dependency::store_dependency_data(
            repository.clone(),
            &state,
            node_of(file).await,
            lore_revision::dependency::DEPENDENCIES_KEY,
            &data,
        )
        .await
        .expect("record the dependency");
    }
    state
}

/// A dependency walk that a cancel stops returns once every task it spawned has ended. The root
/// files are in different node blocks, so a task of each follows its root's dependency, and the
/// hook holds the create of each dependency's directory. Released once the call is cancelled, the
/// task of `r2` finds the cancel at its dependency and stops the walk while the task of `r1` still
/// creates `da`: the walk returns only once that create has ended, cancelled.
#[tokio::test]
async fn a_dependency_walk_stopped_by_a_cancel_returns_once_its_block_tasks_end() {
    let cancellation = lore_revision::runtime::Cancellation::new();
    let sweep = lore_base::cancellation::test_util::start_sweep(&cancellation, 0);
    LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(cancellation.clone()),
            async {
                let temp = TempDir::new("lore-clone-dependency-walk-joins-");
                let (hold_da, release_da, mut held_da) =
                    directory_creates_held_until_released(|path| path.as_str() == "da");
                let (hold_db, release_db, mut held_db) =
                    directory_creates_held_until_released(|path| path.as_str() == "db");
                let hook: PathHook = Arc::new(move |call, path| match path.as_str() {
                    "da" => hold_da(call, path),
                    _ => hold_db(call, path),
                });
                let provider = TestFilesystemProvider::reading(temp.path()).with_path_hook(hook);
                let repository = working_tree_repository_over(
                    temp.path(),
                    Filter::default(),
                    Some(Arc::new(provider)),
                )
                .await;
                let state = state_of_two_dependent_roots(&repository).await;
                let ctx = CloneContext {
                    operation: repository
                        .file_system()
                        .begin_operation()
                        .await
                        .expect("Starting test operation"),
                    repository,
                    state,
                    options: Arc::new(CloneOptions {
                        root_files: vec!["r1".to_string(), "r2".to_string()],
                        ..Default::default()
                    }),
                    stats: Arc::default(),
                    modified_times: Arc::default(),
                };
                let (tx, _rx) = tokio::sync::mpsc::channel::<CloneWorkItem>(16);
                let mut walk = std::pin::pin!(discover_dependencies(ctx, tx));

                let both_held = tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::select! {
                        biased;
                        _ = walk.as_mut() => false,
                        _ = async {
                            held_da.wait_for(|held| *held > 0).await.ok();
                            held_db.wait_for(|held| *held > 0).await.ok();
                        } => true,
                    }
                })
                .await;
                assert_eq!(both_held, Ok(true), "each task holds its create");
                cancellation.cancel();
                let checks = checks_in_clone(&sweep);
                release_db.send_replace(true);
                let returned = tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::select! {
                        biased;
                        _ = walk.as_mut() => true,
                        () = until(|| checks_in_clone(&sweep) > checks) => false,
                    }
                })
                .await;
                assert_eq!(
                    returned,
                    Ok(false),
                    "the walk returned while a task of it was creating a directory"
                );
                release_da.send_replace(true);
                let walked = tokio::time::timeout(Duration::from_secs(30), walk)
                    .await
                    .expect("the walk ends");

                assert!(
                    walked.as_ref().is_err_and(CloneError::is_cancelled),
                    "{walked:?}"
                );
            },
        )
        .await;
    lore_base::cancellation::test_util::end_sweep(&sweep);
}

/// The directories `a` and `a/b`, and the files `a/b/f` and `g`.
fn nested_entries() -> Vec<(String, Node)> {
    vec![
        ("a".to_string(), empty_directory_node()),
        ("a/b".to_string(), empty_directory_node()),
        ("a/b/f".to_string(), file_node(b"f")),
        ("g".to_string(), file_node(b"g")),
    ]
}

/// Files at the root of [`entries_spanning_blocks`].
const SPANNING_ROOT_FILES: usize = BLOCK_NODE_COUNT + 8;

/// The directories `a` and `a/b` and the file `a/b/f`, then [`SPANNING_ROOT_FILES`] files at the
/// root, then the directories `z` and `z/y` and the file `z/y/g`. Staged in this order, the root's
/// entries fill its node block and continue in the next, with a directory tree in each block.
fn entries_spanning_blocks() -> Vec<(String, Node)> {
    let mut entries = vec![
        ("a".to_string(), empty_directory_node()),
        ("a/b".to_string(), empty_directory_node()),
        ("a/b/f".to_string(), file_node(b"f")),
    ];
    entries.extend((0..SPANNING_ROOT_FILES).map(|index| {
        let name = format!("r{index:04}");
        let node = file_node(name.as_bytes());
        (name, node)
    }));
    entries.extend([
        ("z".to_string(), empty_directory_node()),
        ("z/y".to_string(), empty_directory_node()),
        ("z/y/g".to_string(), file_node(b"g")),
    ]);
    entries
}

/// What a warm-up of a state holding `entries` walks down to `levels`, stopping once `stop` answers
/// true, in a repository named after `test`.
async fn warmed(
    test: &str,
    entries: Vec<(String, Node)>,
    levels: u32,
    stop: StopWhen,
) -> WarmedTree {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new(test);
            let repository = working_tree_repository(temp.path()).await;
            let state = State::new();
            for (name, node) in entries {
                stage_single_node(
                    repository.clone(),
                    state.clone(),
                    relative_path(&name),
                    node,
                    Arc::default(),
                    None,
                    FilterMode::Full,
                )
                .await
                .expect("stage the node");
            }
            warm_tree(repository, state, levels, stop)
                .await
                .expect("warm the tree")
        })
        .await
}

/// A warm-up enters directories down to the levels it is given: one level counts the root's
/// directory without entering it, every level counts the whole tree, and no level walks nothing.
/// The nodes share one block.
#[tokio::test]
async fn a_tree_warm_up_walks_the_levels_it_is_given() {
    let test = "a_tree_warm_up_walks_the_levels_it_is_given-";
    let one = warmed(test, nested_entries(), 1, never()).await;
    assert_eq!((one.directories, one.blocks), (1, 1));

    let all = warmed(test, nested_entries(), u32::MAX, never()).await;
    assert_eq!((all.directories, all.blocks), (2, 1));

    let none = warmed(test, nested_entries(), 0, never()).await;
    assert_eq!((none.directories, none.blocks), (0, 0));
}

/// A directory the walk reaches after the root's entries continue into another node block keeps its
/// level there: one level loads both blocks the root's entries span and enters neither directory,
/// and two levels enter both.
#[tokio::test]
async fn a_tree_warm_up_keeps_the_level_across_blocks() {
    let test = "a_tree_warm_up_keeps_the_level_across_blocks-";
    let one = warmed(test, entries_spanning_blocks(), 1, never()).await;
    assert_eq!((one.directories, one.blocks), (2, 2));

    let two = warmed(test, entries_spanning_blocks(), 2, never()).await;
    assert_eq!((two.directories, two.blocks), (4, 2));
}

/// A warm-up that stops midway returns with what it reached. Over the root's entries spanning two
/// blocks, `stop` is asked before the root is read, at the dispatch of the root's entries, by the
/// task loading their first block, and at the dispatch crossing into the second block: answering
/// true on that fourth call, the walk has counted one directory and loaded one block, and returns.
#[tokio::test]
async fn a_tree_warm_up_stopped_midway_returns_what_it_reached() {
    let test = "a_tree_warm_up_stopped_midway_returns_what_it_reached-";
    let asked = Arc::new(AtomicUsize::new(0));
    let stop: StopWhen = Arc::new(move || asked.fetch_add(1, Ordering::Relaxed) >= 3);

    let stopped = warmed(test, entries_spanning_blocks(), 1, stop).await;
    assert_eq!((stopped.directories, stopped.blocks), (1, 1));
}

/// A warm-up told to stop walks and loads nothing.
#[tokio::test]
async fn a_tree_warm_up_told_to_stop_walks_nothing() {
    let test = "a_tree_warm_up_told_to_stop_walks_nothing-";
    let stopped = warmed(test, nested_entries(), u32::MAX, Arc::new(|| true)).await;

    assert_eq!((stopped.directories, stopped.blocks), (0, 0));
}

/// A stored revision whose root holds the directories `a`, `c` and `b`, walked in that order, read
/// anew through a store that holds each read of its second and third node blocks until released:
/// the entries of `a` are in the second block and those of `b`, with `b/y/z` below them, in the
/// third, past the directories `c/d` holds. Answers the repository, the revision's state, the
/// store and the address of the third block.
async fn revision_held_in_its_last_blocks() -> (
    Arc<RepositoryContext>,
    Arc<State>,
    Arc<crate::paged_remote::CountingStore>,
    Hash,
) {
    let (stores, store) = crate::paged_remote::counted_client_stores().await;
    let repository = stores.writer.clone();
    let fillers: Vec<String> = (0..2 * BLOCK_NODE_COUNT)
        .map(|index| format!("c/d/{index:04}"))
        .collect();
    let (first, second) = fillers.split_at(BLOCK_NODE_COUNT);
    let entries: Vec<&str> = ["b", "c", "a", "c/d"]
        .into_iter()
        .chain(first.iter().map(String::as_str))
        .chain(["a/x"])
        .chain(second.iter().map(String::as_str))
        .chain(["b/y", "b/y/z"])
        .collect();
    let held: Vec<(&str, Held<'_>)> = entries
        .into_iter()
        .map(|path| (path, Held::Directory))
        .collect();
    let written = revision_state(&repository, &held).await;
    let revision = stored(&repository, &written).await;
    drop(written);
    let (state, blocks) = read_anew(&repository, revision).await;
    assert_eq!(blocks.len(), 3, "the tree fills three node blocks");
    store.hold_reads_of([blocks[1], blocks[2]]);
    (repository, state, store, blocks[2])
}

/// A tree warm-up that stops returns once the block loads it started have ended. Three levels
/// deep, the walk starts a task for the entries of `a`, in the second block, and one for those of
/// `b`, in the third, and the store holds the load of each. The walk is told to stop once the
/// store holds both at once, which neither task sees as it starts, since each asks before its
/// load. The third block's load is then released alone, and its walk of `b/y` asks: the walk
/// returns only once the second block's load has ended, and counts the three blocks.
#[tokio::test]
async fn a_tree_warm_up_that_stops_returns_once_its_block_loads_end() {
    in_context(async {
        let (repository, state, store, third) = Box::pin(revision_held_in_its_last_blocks()).await;
        let (stop, told) = store.stop_once_held(2);
        let mut walk = Box::pin(warm_tree(repository, state, 3, stop));

        let returned = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                biased;
                _ = walk.as_mut() => true,
                () = async {
                    until(|| store.most_held() >= 2).await;
                    store.release_reads_of(third);
                    until(|| told.load(Ordering::SeqCst)).await;
                } => false,
            }
        })
        .await;
        assert_eq!(
            returned,
            Ok(false),
            "the walk returned with a block load in flight"
        );
        store.release_reads();
        let warmed = tokio::time::timeout(Duration::from_secs(30), walk)
            .await
            .expect("the walk ends")
            .expect("warm the tree");

        assert_eq!(warmed.blocks, 3);
    })
    .await;
}

/// A view whose re-inclusion opens with a wildcard sends discovery into every directory the view
/// excludes. A clone creates such a directory only where content it keeps lands below it, and still
/// creates an empty directory the view keeps.
#[tokio::test]
async fn a_clone_creates_no_directory_the_view_excludes() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-excluded-directories-");
            let mut filter = Filter::default();
            filter.view.add_exclusion("/*").expect("view exclusion");
            filter
                .view
                .add_inclusion("*/saved/config/")
                .expect("view inclusion");
            let repository = working_tree_repository_filtered(temp.path(), filter).await;
            let empty_file = Node {
                address: Default::default(),
                ..file_node(b"")
            };
            let state = State::new();
            for (name, node) in [
                ("game", empty_directory_node()),
                ("game/saved", empty_directory_node()),
                ("game/saved/config", empty_directory_node()),
                ("game/saved/config/a.ini", empty_file),
                ("game/saved/config/kept", empty_directory_node()),
                ("game/saved/logs", empty_directory_node()),
                ("game/saved/logs/l.log", empty_file),
                ("engine", empty_directory_node()),
                ("engine/empty", empty_directory_node()),
            ] {
                stage_single_node(
                    repository.clone(),
                    state.clone(),
                    relative_path(name),
                    node,
                    Arc::default(),
                    None,
                    FilterMode::empty(),
                )
                .await
                .expect("stage the node");
            }
            let ctx = CloneContext {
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
            };

            clone_in_path(ctx).await.expect("clone under the view");

            let exists = |path: &str| on_disk(&temp, &relative_path(path)).exists();
            assert_eq!(
                (
                    exists("game/saved/config/a.ini"),
                    exists("game/saved/config/kept"),
                    exists("game/saved/logs"),
                    exists("engine"),
                ),
                (true, true, false, false),
                "the clone holds what the view keeps and no directory it excludes"
            );
        })
        .await;
}

/// The directories and files below `root`, as sorted paths relative to it, a directory's ending
/// in `/`.
fn tree_on_disk(root: &std::path::Path) -> Vec<String> {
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
            if path.is_dir() {
                found.push(format!("{relative}/"));
                pending.push(path);
            } else {
                found.push(relative);
            }
        }
    }
    found.sort();
    found
}

/// Clones a revision holding `entries` under the view `rules`, answering what the clone holds as
/// [`tree_on_disk`] lists it. An entry ending in `/` is a directory and any other an empty file,
/// and every ancestor of an entry is a directory.
pub(crate) async fn cloned_tree(rules: &[&str], entries: &[&str]) -> Vec<String> {
    cloned_tree_and_stats(rules, entries).await.0
}

/// [`cloned_tree`], with the statistics of the clone.
async fn cloned_tree_and_stats(rules: &[&str], entries: &[&str]) -> (Vec<String>, Arc<CloneStats>) {
    clone_of(rules, (entries, &[])).await
}

/// [`cloned_tree`] of a revision also holding a link node, linking no repository, at each of
/// `links`.
pub(crate) async fn cloned_tree_with_links(
    rules: &[&str],
    entries: &[&str],
    links: &[&str],
) -> Vec<String> {
    clone_of(rules, (entries, links)).await.0
}

/// [`cloned_tree_and_stats`] of a revision holding `entries` and the link nodes `links`.
async fn clone_of(
    rules: &[&str],
    (entries, links): (&[&str], &[&str]),
) -> (Vec<String>, Arc<CloneStats>) {
    let temp = TempDir::new("lore-clone-view-directories-");
    let repository =
        working_tree_repository_filtered(temp.path(), crate::helper::test_filter(&[], rules)).await;
    let stats = Arc::new(CloneStats::default());
    let state = staged_tree(&repository, entries, links).await;
    let ctx = CloneContext {
        operation: repository
            .file_system()
            .begin_operation()
            .await
            .expect("Starting test operation"),
        repository,
        state,
        options: Arc::default(),
        stats: stats.clone(),
        modified_times: Arc::default(),
    };
    clone_in_path(ctx).await.expect("clone under the view");
    let tree = tree_on_disk(temp.path())
        .into_iter()
        .filter(|path| !path.starts_with(".lore"))
        .collect();
    (tree, stats)
}

/// A State over `repository` holding `entries`, an entry ending in `/` a directory and any other
/// an empty file, and a link node, linking no repository, at each of `links`. Every ancestor of
/// one is a directory.
pub(crate) async fn staged_tree(
    repository: &Arc<RepositoryContext>,
    entries: &[&str],
    links: &[&str],
) -> Arc<State> {
    let state = State::new();
    let mut staged = Vec::<String>::new();
    let staging = entries.iter().map(|entry| (entry, false));
    for (entry, link) in staging.chain(links.iter().map(|link| (link, true))) {
        let mut prefix = String::new();
        for component in entry.trim_end_matches('/').split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            if staged.contains(&prefix) {
                continue;
            }
            let node = if prefix.len() < entry.len() {
                empty_directory_node()
            } else if link {
                Node {
                    flags: NodeFlags::Link.bits(),
                    ..empty_directory_node()
                }
            } else {
                Node {
                    address: Default::default(),
                    ..file_node(b"")
                }
            };
            stage_single_node(
                repository.clone(),
                state.clone(),
                relative_path(&prefix),
                node,
                Arc::default(),
                None,
                FilterMode::empty(),
            )
            .await
            .expect("stage the node");
            staged.push(prefix.clone());
        }
    }
    state
}

/// A view's rules, the entries of a revision, and what an instance cloned at that revision under
/// that view holds.
pub(crate) type ClonedCase = (
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);

/// Every table of cases the tests of [`assert_cloned_trees`] check, but for
/// [`a_clone_creates_a_directory_whose_excluded_entries_span_blocks_only_where_named`]'s, whose
/// entries are built ([`spanning_entries`]).
pub(crate) const CLONED_TREE_CASES: &[&[ClonedCase]] = &[
    EXAMPLE_VIEW_CASES,
    KEPT_DIRECTORY_CASES,
    NAMED_DIRECTORY_CASES,
    BELOW_EXCLUDED_SUBTREE_CASES,
    DIRECTORY_OR_CONTENT_CASES,
    EXCLUDED_DIRECTORY_CASES,
    UNNAMED_KEPT_DIRECTORY_CASES,
    HOLDING_CASES,
    NO_VIEW_CASES,
];

/// Asserts that a clone of `entries` under each view in `cases` holds exactly what the case lists.
async fn assert_cloned_trees(cases: &[(&[&str], &[&str], &[&str])]) {
    for (rules, entries, expected) in cases {
        assert_eq!(
            cloned_tree(rules, entries).await,
            *expected,
            "a clone of {entries:?} under {rules:?}"
        );
    }
}

/// The cases of [`a_clone_under_the_example_view_creates_what_it_keeps_and_not_a_d`].
pub(crate) const EXAMPLE_VIEW_CASES: &[ClonedCase] = &[(
    &["**", "!/a/**/*.bat", "!/a/b/", "!/a/c/file.txt"],
    &[
        "a/b/x.txt",
        "a/c/file.txt",
        "a/c/other.txt",
        "a/d/some.thing",
        "a/e/run.bat",
        "a/e/f/deep.bat",
    ],
    &[
        "a/",
        "a/b/",
        "a/b/x.txt",
        "a/c/",
        "a/c/file.txt",
        "a/e/",
        "a/e/f/",
        "a/e/f/deep.bat",
        "a/e/run.bat",
    ],
)];

/// The view `**`, `!/a/**/*.bat`, `!/a/b/`, `!/a/c/file.txt`: `/a/b`, which the view keeps, and
/// `/a/c` and `/a/e/f`, which hold a file the view keeps, are created with `/a` above them, and
/// `/a/d`, which the walk enters only because the `.bat` re-inclusion could match below it, is
/// not.
#[tokio::test]
async fn a_clone_under_the_example_view_creates_what_it_keeps_and_not_a_d() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(EXAMPLE_VIEW_CASES).await;
        })
        .await;
}

/// The cases of [`a_clone_creates_no_directory_holding_nothing_the_view_keeps`].
pub(crate) const KEPT_DIRECTORY_CASES: &[ClonedCase] = &[
    (
        &["*.bat", "*.uasset"],
        &["a/b/c/x.bat", "a/b/y.uasset", "a/z.bat", "d/kept.txt"],
        &["d/", "d/kept.txt"],
    ),
    (
        &["/drop/**/*.txt"],
        &["drop/a/x.txt", "drop/b/c/y.txt", "drop/k.bat"],
        &["drop/", "drop/k.bat"],
    ),
    (&["/a/*"], &["a/x.txt", "a/b/y.txt", "c.txt"], &["c.txt"]),
    (&["/a/**"], &["a/x.txt", "a/b/y.txt", "c.txt"], &["c.txt"]),
    (
        &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
        &[
            "foo/top.txt",
            "foo/other/o.txt",
            "foo/bar/b.txt",
            "foo/bar/something/specific/s.txt",
            "foo/bar/something/specific/deep/d.txt",
        ],
        &["foo/", "foo/bar/", "foo/bar/b.txt"],
    ),
];

/// A clone creates no directory holding nothing the view keeps, though the view keeps the
/// directory, where no rule names it: nested directories holding only files extension rules or a
/// file pattern exclude, `a` under `/a/*` and `/a/**`, which exclude what `a` holds and not `a`,
/// and under `/foo/`, `!/foo/bar/`, `/foo/bar/something/specific/` the directory
/// `foo/bar/something`, which holds only the excluded `specific`.
#[tokio::test]
async fn a_clone_creates_no_directory_holding_nothing_the_view_keeps() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(KEPT_DIRECTORY_CASES).await;
        })
        .await;
}

/// A view leaving out files by pattern creates only the directories holding a kept file, where
/// the rule of revision 2738, which created every directory the view keeps, created them all: of
/// the nine directories below, the view keeps every one, and four hold a kept file.
#[tokio::test]
async fn a_pattern_view_creates_only_the_directories_holding_a_kept_file() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let rules: &[&str] = &["/Plugins/**/*.uasset"];
            let entries: &[&str] = &[
                "Plugins/P0/Content/D0/a.uasset",
                "Plugins/P0/Content/D0/k.txt",
                "Plugins/P0/Content/D1/a.uasset",
                "Plugins/P1/Content/D0/a.uasset",
                "Plugins/P1/Content/D1/b.uasset",
            ];
            let filter = crate::helper::test_filter(&[], rules);
            let kept = [
                "Plugins",
                "Plugins/P0",
                "Plugins/P0/Content",
                "Plugins/P0/Content/D0",
                "Plugins/P0/Content/D1",
                "Plugins/P1",
                "Plugins/P1/Content",
                "Plugins/P1/Content/D0",
                "Plugins/P1/Content/D1",
            ]
            .into_iter()
            .filter(|directory| {
                !filter
                    .exclusion_states(&relative_path(directory))
                    .excluded(FilterMode::View)
            })
            .count();
            assert_eq!(kept, 9, "the view keeps every directory");
            assert_eq!(
                cloned_tree(rules, entries).await,
                [
                    "Plugins/",
                    "Plugins/P0/",
                    "Plugins/P0/Content/",
                    "Plugins/P0/Content/D0/",
                    "Plugins/P0/Content/D0/k.txt",
                ],
                "a clone under {rules:?} creates the four directories above k.txt, and none of \
                 the five others the view keeps"
            );
        })
        .await;
}

/// The cases of [`a_clone_creates_a_directory_the_view_names_whatever_it_holds`].
pub(crate) const NAMED_DIRECTORY_CASES: &[ClonedCase] = &[
    (
        &["**", "!/a/b/", "/a/b/*"],
        &["a/b/x.txt", "a/b/c/y.txt", "a/z.txt"],
        &["a/", "a/b/"],
    ),
    (&["**", "!/a/b/", "/a/b/*"], &["a/b/"], &["a/", "a/b/"]),
    (
        &["!/a/b/", "/a/b/*"],
        &["a/b/x.txt", "a/b/c/y.txt"],
        &["a/", "a/b/"],
    ),
    (
        &["/foo/", "!/foo/bar/", "/foo/bar/*"],
        &["foo/bar/b.txt", "foo/bar/x/y.txt"],
        &["foo/", "foo/bar/"],
    ),
    (
        &["/*", "!*/Saved/Config/", "/*/Saved/Config/*"],
        &[
            "Engine/Saved/Config/a.ini",
            "Game/Saved/Config/b.ini",
            "Game/Saved/Logs/l.txt",
        ],
        &[
            "Engine/",
            "Engine/Saved/",
            "Engine/Saved/Config/",
            "Game/",
            "Game/Saved/",
            "Game/Saved/Config/",
        ],
    ),
    (
        &["/*", "!/Engine/Content/", "/Engine/Content/*"],
        &["Engine/Content/a.uasset", "Engine/Source/s.cpp", "top.txt"],
        &["Engine/", "Engine/Content/"],
    ),
    (
        &["/*", "!/Engine/Content", "/Engine/Content/*"],
        &["Engine/Content/a.uasset"],
        &["Engine/", "Engine/Content/"],
    ),
    (
        &["/Plugins/**/*.uasset", "!/Plugins/*/"],
        &["Plugins/P0/Content/a.uasset", "Plugins/P1/b.uasset"],
        &["Plugins/", "Plugins/P0/", "Plugins/P1/"],
    ),
];

/// A clone creates a directory the view names, with each ancestor as its parent, whether the
/// revision holds it empty or the view excludes everything in it: `!/a/b/` under `**`, a line
/// naming a directory the view already keeps, each directory a directory glob names, a literal
/// path, and the how-to's view that keeps `Engine/Content`. A directory the view keeps without
/// naming it is created only for what is placed in it.
#[tokio::test]
async fn a_clone_creates_a_directory_the_view_names_whatever_it_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(NAMED_DIRECTORY_CASES).await;
        })
        .await;
}

/// The entries of [`BELOW_EXCLUDED_SUBTREE_CASES`].
const BELOW_EXCLUDED_SUBTREE_ENTRIES: &[&str] = &[
    "Engine/a.txt",
    "Engine/Secret/Platform/x.txt",
    "Engine/Secret/Platform/Sub/y.txt",
    "Engine/Secret/Other/z.txt",
];
/// The cases of [`a_clone_creates_no_directory_below_an_excluded_subtree_but_above_what_it_places`].
pub(crate) const BELOW_EXCLUDED_SUBTREE_CASES: &[ClonedCase] = &[
    (
        &["/*", "!/Engine/**", "/Engine/Secret/"],
        BELOW_EXCLUDED_SUBTREE_ENTRIES,
        &["Engine/", "Engine/a.txt"],
    ),
    (
        &[
            "/*",
            "!/Engine/**",
            "/Engine/Secret/",
            "!/Engine/Secret/Platform/Sub/y.txt",
        ],
        BELOW_EXCLUDED_SUBTREE_ENTRIES,
        &[
            "Engine/",
            "Engine/Secret/",
            "Engine/Secret/Platform/",
            "Engine/Secret/Platform/Sub/",
            "Engine/Secret/Platform/Sub/y.txt",
            "Engine/a.txt",
        ],
    ),
];

/// A directory below a subtree the view excludes is created only as the parent of what the view
/// places below it, so the working tree leaves out the names of the folders it holds: under `/*`,
/// `!/Engine/**`, `/Engine/Secret/`, neither `Engine/Secret` nor a folder in it is created, and a
/// re-inclusion of one file below them creates the directories above that file alone.
#[tokio::test]
async fn a_clone_creates_no_directory_below_an_excluded_subtree_but_above_what_it_places() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(BELOW_EXCLUDED_SUBTREE_CASES).await;
        })
        .await;
}

/// The entries of [`DIRECTORY_OR_CONTENT_CASES`].
const TELLS_ENTRIES: &[&str] = &["a/f.txt", "a/b/g.txt", "a/b/c/", "a/e/", "z.txt"];
/// What cloning [`TELLS_ENTRIES`] holds where it keeps everything below `a`.
const TELLS_BELOW_EVERYTHING: &[&str] = &["a/", "a/b/", "a/b/c/", "a/b/g.txt", "a/e/", "a/f.txt"];

/// The cases of [`a_clone_tells_a_directory_from_what_it_holds`].
pub(crate) const DIRECTORY_OR_CONTENT_CASES: &[ClonedCase] = &[
    (&["/a"], TELLS_ENTRIES, &["z.txt"]),
    (&["/a/"], TELLS_ENTRIES, &["z.txt"]),
    (&["/a/*"], TELLS_ENTRIES, &["z.txt"]),
    (&["/a/**"], TELLS_ENTRIES, &["z.txt"]),
    (&["**", "!/a"], TELLS_ENTRIES, TELLS_BELOW_EVERYTHING),
    (&["**", "!/a/"], TELLS_ENTRIES, TELLS_BELOW_EVERYTHING),
    (&["**", "!/a/*"], TELLS_ENTRIES, &["a/", "a/e/", "a/f.txt"]),
    (&["**", "!/a/**"], TELLS_ENTRIES, TELLS_BELOW_EVERYTHING),
    (&["/*", "!/a/*"], TELLS_ENTRIES, TELLS_BELOW_EVERYTHING),
    (&["**", "!/a"], &["a/"], &["a/"]),
    (&["**", "!/a/"], &["a/"], &["a/"]),
    (&["**", "!/a/*"], &["a/"], &[]),
    (&["**", "!/a/**"], &["a/"], &[]),
    (
        &["/a/*", "!/a/b/*"],
        &["a/b/c/d.txt"],
        &["a/", "a/b/", "a/b/c/", "a/b/c/d.txt"],
    ),
    (&["/a/**", "!/a/b/*"], &["a/b/c/d.txt"], &[]),
];

/// A clone tells a directory from what it holds. An exclusion of `/a` or `/a/` excludes `a` and
/// everything in it, and one of `/a/*` or `/a/**` excludes what `a` holds and keeps `a`, which
/// holding nothing kept isn't created. Below `**`, a re-inclusion of `!/a` or `!/a/` keeps `a` and
/// everything in it, `!/a/*` keeps the entries of `a` and nothing below them, and `!/a/**` keeps
/// everything below `a`: under the last two `a` is created as the parent of what they keep, and
/// not when it is empty. Below `/*`, which excludes only the top level, `!/a/*` keeps everything
/// below `a`. Followed by `!/a/b/*`, `/a/*` lets what lies below `a/b/c` follow it, and `/a/**`
/// still excludes it.
#[tokio::test]
async fn a_clone_tells_a_directory_from_what_it_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(DIRECTORY_OR_CONTENT_CASES).await;
        })
        .await;
}

/// The cases of [`a_clone_creates_a_directory_the_view_excludes_only_above_what_it_keeps`].
pub(crate) const EXCLUDED_DIRECTORY_CASES: &[ClonedCase] = &[
    (
        &["/*", "!*/Saved/Config/"],
        &["Engine/Build/b.txt", "Engine/Saved/Logs/l.txt"],
        &[],
    ),
    (
        &["**", "!/a/**/*.bat"],
        &["a/b/x.txt", "a/c/y.bat"],
        &["a/", "a/c/", "a/c/y.bat"],
    ),
    (&["**", "!/a/b/c/"], &["a/b/x.txt"], &[]),
];

/// A clone creates a directory the view excludes only as the parent of what it creates below it:
/// not `Engine` under `/*`, `!*/Saved/Config/` with no `Saved/Config` in the revision, not `a/b`
/// under `**`, `!/a/**/*.bat` when it holds no `.bat` file, and not `a` under `**`, `!/a/b/c/`
/// with no `a/b/c` in the revision.
#[tokio::test]
async fn a_clone_creates_a_directory_the_view_excludes_only_above_what_it_keeps() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(EXCLUDED_DIRECTORY_CASES).await;
        })
        .await;
}

/// The cases of [`a_clone_creates_an_unnamed_kept_directory_whose_entries_the_view_excludes_only_empty`].
pub(crate) const UNNAMED_KEPT_DIRECTORY_CASES: &[ClonedCase] = &[
    (
        &["**", "!/a/*", "/a/*/*"],
        &["a/b/x.txt", "a/b/c/y.txt"],
        &[],
    ),
    (&["**", "!/a/*", "/a/*/*"], &["a/b/"], &["a/", "a/b/"]),
    (&["/a/*"], &["a/x.txt"], &[]),
    (&["/a/*"], &["a/"], &["a/"]),
];

/// A clone creates a directory the view keeps without naming it, whose entries the view excludes,
/// only where the revision holds it empty, with each ancestor as its parent: `a/b` under `**`,
/// `!/a/*`, `/a/*/*`, which a file glob keeps, and `a` under `/a/*`.
#[tokio::test]
async fn a_clone_creates_an_unnamed_kept_directory_whose_entries_the_view_excludes_only_empty() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(UNNAMED_KEPT_DIRECTORY_CASES).await;
        })
        .await;
}

/// The cases of [`a_clone_creates_each_directory_holding_what_it_keeps`].
pub(crate) const HOLDING_CASES: &[ClonedCase] = &[
    (
        &["*.bat"],
        &["a/b/c/d/kept.txt", "a/b/x.bat"],
        &["a/", "a/b/", "a/b/c/", "a/b/c/d/", "a/b/c/d/kept.txt"],
    ),
    (
        &["**", "!/a/c/file.txt"],
        &["a/c/file.txt", "a/c/other.txt"],
        &["a/", "a/c/", "a/c/file.txt"],
    ),
    (&["*.bat"], &["e/f/", "e/g.bat"], &["e/", "e/f/"]),
];

/// A clone creates every directory that holds, at any depth, an entry it creates: the chain above
/// a kept file, the excluded directories above a file a re-inclusion keeps, and a directory the
/// repository holds empty with the chain above it.
#[tokio::test]
async fn a_clone_creates_each_directory_holding_what_it_keeps() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(HOLDING_CASES).await;
        })
        .await;
}

/// A clone creates the directories above a file it keeps with the file, in one call for the file's
/// parent: under `!/a/**`, which keeps every directory below `a`, two files in sibling directories
/// cost one call each, and the clone holds the same tree.
#[tokio::test]
async fn a_clone_creates_the_directories_above_a_file_with_the_file() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (tree, stats) =
                cloned_tree_and_stats(&["**", "!/a/**"], &["a/b/c/f.txt", "a/b/d/g.txt"]).await;
            assert_eq!(
                tree,
                [
                    "a/",
                    "a/b/",
                    "a/b/c/",
                    "a/b/c/f.txt",
                    "a/b/d/",
                    "a/b/d/g.txt"
                ]
            );
            assert_eq!(
                stats.created_parents.len(),
                2,
                "one directory call per file"
            );
        })
        .await;
}

/// A clone creates a chain of directories no file is written in with one call for its deepest
/// directory, which the revision holds empty: under `*.bat`, the empty `a/b/c` costs one call for
/// `a`, `a/b` and `a/b/c`, and `a/b/c` holding only a `.bat` file costs none. Under `/foo/`,
/// `!/foo/bar/`, `/foo/bar/something/specific/`, the file written in `foo/bar` creates it with
/// `foo`, and `foo/bar/something`, holding only the excluded `specific`, costs none.
#[tokio::test]
async fn a_clone_creates_a_chain_of_directories_with_one_call() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            type Case = (
                &'static [&'static str],
                &'static [&'static str],
                &'static [&'static str],
                usize,
            );
            let cases: &[Case] = &[
                (&["*.bat"], &["a/b/c/"], &["a/", "a/b/", "a/b/c/"], 1),
                (&["*.bat"], &["a/b/c/x.bat"], &[], 0),
                (
                    &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
                    &["foo/bar/b.txt", "foo/bar/something/specific/s.txt"],
                    &["foo/", "foo/bar/", "foo/bar/b.txt"],
                    1,
                ),
            ];
            for (rules, entries, expected, calls) in cases {
                let (tree, stats) = cloned_tree_and_stats(rules, entries).await;
                assert_eq!(tree, *expected, "a clone of {entries:?} under {rules:?}");
                assert_eq!(
                    stats.created_parents.len(),
                    *calls,
                    "the directory calls of a clone of {entries:?} under {rules:?}"
                );
            }
        })
        .await;
}

/// The entries of [`a_clone_creates_a_directory_whose_excluded_entries_span_blocks_only_where_named`]:
/// files in `d` enough to continue into another node block.
pub(crate) fn spanning_entries() -> Vec<String> {
    (0..SPANNING_ROOT_FILES)
        .map(|index| format!("d/f{index:04}"))
        .collect()
}

/// The views of [`a_clone_creates_a_directory_whose_excluded_entries_span_blocks_only_where_named`]:
/// one naming `d` and one keeping it without naming it, each alone and with a re-inclusion of the
/// last file, which lies in the second block.
pub(crate) fn spanning_views() -> [Vec<String>; 4] {
    let reincluded = format!("!/d/f{:04}", SPANNING_ROOT_FILES - 1);
    let named = || vec!["!/d/".to_owned(), "/d/*".to_owned()];
    let kept = || vec!["/d/*".to_owned()];
    let with = |mut view: Vec<String>| {
        view.push(reincluded.clone());
        view
    };
    [named(), kept(), with(named()), with(kept())]
}

/// A clone whose directory's excluded entries continue into another node block creates the
/// directory where the view names it, creates no such directory the view keeps without naming it,
/// and creates the parent of a file the view keeps in the second block either way.
#[tokio::test]
async fn a_clone_creates_a_directory_whose_excluded_entries_span_blocks_only_where_named() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let entries = spanning_entries();
            let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
            let last = format!("d/f{:04}", SPANNING_ROOT_FILES - 1);
            let expected: [&[&str]; 4] = [&["d/"], &[], &["d/", &last], &["d/", &last]];
            for (view, expected) in spanning_views().iter().zip(expected) {
                let view: Vec<&str> = view.iter().map(String::as_str).collect();
                assert_eq!(
                    cloned_tree(&view, &entries).await,
                    expected,
                    "a clone of the spanning entries under {view:?}"
                );
            }
        })
        .await;
}

/// The cases of [`a_clone_with_no_view_creates_every_directory`].
pub(crate) const NO_VIEW_CASES: &[ClonedCase] = &[(
    &[],
    &["a/b/x.bat", "c/", "d/e/"],
    &["a/", "a/b/", "a/b/x.bat", "c/", "d/", "d/e/"],
)];

/// A clone with no view creates every directory the revision holds, empty or not.
#[tokio::test]
async fn a_clone_with_no_view_creates_every_directory() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_cloned_trees(NO_VIEW_CASES).await;
        })
        .await;
}

/// The missing file finishes before discovery supplies more work. Files supplied after the
/// consumer observes that error must still be written, and the original error must survive.
#[tokio::test]
async fn clone_continues_after_a_missing_file() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-continue-");
            let repository = working_tree_repository(temp.path()).await;
            let stats = Arc::new(CloneStats::default());
            let ctx = CloneContext {
                operation: repository.file_system().begin_operation().await.unwrap(),
                repository: repository.clone(),
                state: State::new(),
                options: Arc::default(),
                stats: stats.clone(),
                modified_times: Arc::default(),
            };
            let (tx, rx) = tokio::sync::mpsc::channel(3);
            tx.try_send(CloneWorkItem {
                repository: repository.clone(),
                node: file_node(b"obliterated"),
                repository_path: relative_path("missing.txt"),
            })
            .unwrap();
            let mut consumer = std::pin::pin!(clone_execute(rx, ctx));
            assert!(futures::poll!(&mut consumer).is_pending());
            // Only this test polls the consumer. Reacquiring every permit waits for the
            // missing file's task to finish without letting the consumer accept another file.
            let permits = stats.file_inflight.available_permits() as u32
                + stats.file_inflight_count.load(Ordering::Relaxed) as u32;
            drop(stats.file_inflight.acquire_many(permits).await.unwrap());
            for name in ["first.txt", "last.txt"] {
                tx.try_send(CloneWorkItem {
                    repository: repository.clone(),
                    node: Node {
                        address: Default::default(),
                        ..file_node(b"")
                    },
                    repository_path: relative_path(name),
                })
                .unwrap();
            }
            drop(tx);
            let error = consumer
                .await
                .expect_err("missing content must fail the operation");
            assert!(caused_by::<AddressNotFound>(&error));
            for name in ["first.txt", "last.txt"] {
                assert_eq!(std::fs::read(temp.path().join(name)).unwrap(), b"");
            }
            assert_eq!(stats.complete.file_complete.load(Ordering::Relaxed), 2);
        })
        .await;
}

/// A revision can hold a node named for a Windows drive, which a writer that skips the name rules
/// stores. A clone skips the node, so nothing is created for it, and writes its siblings. On
/// Windows the name would take the path out of the working tree.
#[tokio::test]
async fn a_clone_skips_a_node_named_for_a_drive() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-drive-name-");
            let repository = working_tree_repository(temp.path()).await;
            let empty_file = Node {
                address: Default::default(),
                ..file_node(b"")
            };
            let state = State::new();
            for (name, node) in [
                ("alpha", empty_file),
                ("drive", empty_directory_node()),
                ("omega", empty_file),
            ] {
                stage_single_node(
                    repository.clone(),
                    state.clone(),
                    relative_path(name),
                    node,
                    Arc::default(),
                    None,
                    FilterMode::Full,
                )
                .await
                .expect("stage the node");
            }

            let planted = state
                .find_subnode(repository.clone(), ROOT_NODE, hash_string("drive"))
                .await
                .expect("the placeholder resolves");
            let block_index = NodeBlock::index(planted);
            let block = state
                .block_with_nametable(repository.clone(), block_index)
                .await
                .expect("the block reads back");
            {
                let mut writer = block.write_for_tests();
                let node = writer.node(Node::index(planted));
                let (offset, length) = (node.name_offset, node.name_length);
                node.name_hash = hash_string("C:");
                let (offset, length) = writer
                    .node_name_store_unchecked(b"C:", offset, length)
                    .expect("the unchecked store accepts the name");
                let node = writer.node(Node::index(planted));
                node.name_offset = offset;
                node.name_length = length;
                writer.mark_dirty();
            }
            state.block_modified_for_tests(block, block_index);

            let ctx = CloneContext {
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
            };
            clone_in_path(ctx)
                .await
                .expect("clone past the planted node");

            let mut names: Vec<_> = std::fs::read_dir(temp.path())
                .expect("list the working tree")
                .map(|entry| entry.expect("an entry").file_name())
                .filter(|name| name != ".lore")
                .collect();
            names.sort();
            assert_eq!(names, ["alpha", "omega"]);
        })
        .await;
}

/// A clone whose check finds no metadata of its branch, which another writer stored before the
/// clone's own write, leaves that metadata, and claims no name for the branch.
#[tokio::test]
async fn a_clone_leaves_metadata_another_writer_stored_after_its_check() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let checked = Arc::new(AtomicBool::new(false));
            let check = checked.clone();
            let repository = crate::branch::hooked_repository(move |call, _key, _key_type| {
                if call == StoreCall::Load && !check.swap(true, Ordering::SeqCst) {
                    return Err(StoreError::internal(
                        "the clone's check reads before the other writer's store",
                    ));
                }
                Ok(())
            })
            .await;
            let cloned = BranchId::from([2; 16]);
            let stored = Hash::from([6; 32]);
            branch::mutable_try_store(
                repository.clone(),
                branch::METADATA,
                cloned,
                Hash::default(),
                stored,
            )
            .await
            .expect("another writer stores the branch's metadata");

            store_cloned_branch(
                repository.clone(),
                cloned,
                "cloned".to_string(),
                Hash::from([5; 32]),
                Hash::default(),
            )
            .await
            .expect("the clone stores its branch");

            assert_eq!(
                branch::metadata_hash(repository.clone(), cloned).await.ok(),
                Some(stored)
            );
            assert_eq!(
                branch::load_name_to_id_local(repository, "cloned")
                    .await
                    .ok(),
                None
            );
        })
        .await;
}

/// A clone that stores its branch where another live branch holds the branch's name succeeds: it
/// stores the cloned revision as the branch's latest and last sync, and the name stays with the
/// other branch.
#[tokio::test]
async fn a_clone_leaves_a_name_another_branch_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository = null_repository().await;
            let (holder, cloned) = (BranchId::from([1; 16]), BranchId::from([2; 16]));
            let revision = Hash::from([3; 32]);
            branch::create_record(
                repository.clone(),
                holder,
                "cloned",
                branch::default_category(),
                "creator",
                1,
                Vec::new(),
                None,
                Hash::from([4; 32]),
                branch::BranchLatestStatus::Divergent,
                BranchId::default(),
            )
            .await
            .expect("an unclaimed name is written");

            store_cloned_branch(
                repository.clone(),
                cloned,
                "cloned".to_string(),
                Hash::from([5; 32]),
                revision,
            )
            .await
            .expect("the clone stores its branch");

            assert_eq!(
                branch::load_latest_local(repository.clone(), cloned)
                    .await
                    .ok(),
                Some(revision)
            );
            assert_eq!(
                branch::load_last_sync(repository.clone(), cloned)
                    .await
                    .ok(),
                Some(revision)
            );
            assert_eq!(
                branch::load_name_to_id_local(repository, "cloned")
                    .await
                    .ok(),
                Some(holder)
            );
        })
        .await;
}

/// Where a cancel of the call stops the comparison with the file at the path, the write fails with
/// `Cancelled`, with `force` too, and leaves the file as it is: the file holds content of the
/// node's size that differs from it, and no store holds the node's content, so the comparison
/// hashes the file.
#[tokio::test]
async fn a_write_whose_compare_is_cancelled_fails_as_cancelled_and_keeps_the_file() {
    let cancellation = lore_revision::runtime::Cancellation::new();
    cancellation.cancel();
    LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution_with(
                LoreGlobalArgs {
                    force: 1,
                    ..LoreGlobalArgs::default()
                },
                cancellation,
            ),
            async {
                let temp = TempDir::new("clone-cancelled-compare-");
                let held: Vec<u8> = (0..256 * 1024u32).map(|index| index as u8).collect();
                std::fs::write(temp.path().join("held.bin"), &held).expect("write the held file");
                let mut node_content = held.clone();
                node_content[0] ^= 0xff;
                let repository = working_tree_repository(temp.path()).await;
                apply_clone_settings(&repository, &CloneOptions::default());
                let writes = Arc::new(FileWriteContext {
                    operation: repository
                        .file_system()
                        .begin_operation()
                        .await
                        .expect("Starting test operation"),
                    options: Arc::default(),
                    stats: Arc::default(),
                });
                let permit = Arc::new(tokio::sync::Semaphore::new(1))
                    .acquire_owned()
                    .await
                    .expect("a write permit");

                let written = clone_file(
                    writes,
                    repository,
                    file_node(&node_content),
                    relative_path("held.bin"),
                    permit,
                )
                .await;

                assert!(
                    written.as_ref().is_err_and(CloneError::is_cancelled),
                    "{written:?}"
                );
                assert_eq!(
                    std::fs::read(temp.path().join("held.bin")).expect("read the held file"),
                    held
                );
            },
        )
        .await;
}

/// Runs the work `run` makes twice, each under a call of its own: first counting its checks, then
/// cancelling it at the first check it made between the fragments of a file, and answers the second
/// run's output.
pub(crate) async fn cancelled_between_fragments<T, F: std::future::Future<Output = T>>(
    run: impl Fn() -> F,
) -> T {
    let counted = lore_revision::runtime::Cancellation::new();
    let counting = lore_base::cancellation::test_util::start_sweep(&counted, 0);
    LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(counted.clone()),
            run(),
        )
        .await;
    lore_base::cancellation::test_util::end_sweep(&counting);
    let between_fragments = counting
        .sites()
        .into_iter()
        .find(|site| {
            site.file()
                .replace('\\', "/")
                .ends_with("lore-storage/src/defragment.rs")
        })
        .expect("the work checks between the fragments of a file");
    let cancellation = lore_revision::runtime::Cancellation::new();
    let sweep =
        lore_base::cancellation::test_util::start_sweep_at(&cancellation, between_fragments);
    let output = LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(cancellation.clone()),
            run(),
        )
        .await;
    lore_base::cancellation::test_util::end_sweep(&sweep);
    output
}

/// A write of a file taken from the channel that fails with `Cancelled`, as a cancel of the call
/// stops it between the fragments of its content, stops the files taken: a file sent once that
/// write has ended is not written, and the cancel is answered.
#[tokio::test]
async fn a_write_that_fails_as_cancelled_stops_the_files_taken_from_the_channel() {
    let (result, written, second_exists) = cancelled_between_fragments(|| async {
        let temp = TempDir::new("clone-cancelled-write-stops-");
        let repository = working_tree_repository(temp.path()).await;
        apply_clone_settings(&repository, &CloneOptions::default());
        let content: Vec<u8> = (0..1024u32).map(|index| index as u8).collect();
        let first = stored_as_list(&repository, &content, 256).await;
        let second = stored_as_list(&repository, &content[..512], 256).await;
        let stats = Arc::new(CloneStats::default());
        let ctx = CloneContext {
            operation: repository
                .file_system()
                .begin_operation()
                .await
                .expect("Starting test operation"),
            repository: repository.clone(),
            state: State::new(),
            options: Arc::default(),
            stats: stats.clone(),
            modified_times: Arc::default(),
        };
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let consumer = lore_spawn!(clone_execute(rx, ctx));
        tx.send(CloneWorkItem {
            repository: repository.clone(),
            node: first,
            repository_path: relative_path("first.bin"),
        })
        .await
        .expect("send the first file");
        tokio::time::timeout(Duration::from_secs(10), async {
            while stats.complete.file_count.load(Ordering::Acquire) == 0
                || stats.file_inflight_count.load(Ordering::Acquire) > 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first file's write ends");
        let _sent = tx
            .send(CloneWorkItem {
                repository: repository.clone(),
                node: second,
                repository_path: relative_path("second.bin"),
            })
            .await;
        drop(tx);

        let result = consumer.await.expect("the consumer joins");
        (
            result,
            stats.complete.file_count.load(Ordering::Acquire),
            temp.path().join("second.bin").exists(),
        )
    })
    .await;

    assert!(
        result.as_ref().is_err_and(CloneError::is_cancelled),
        "{result:?}"
    );
    assert_eq!(written, 1);
    assert!(!second_exists);
}

/// Fails a load of a branch's metadata, as a store that cannot read it does, for the hook of a
/// [`HookedStore`].
fn refusing_branch_metadata(
    call: StoreCall,
    key_type: lore_storage::store_types::KeyType,
) -> Result<(), StoreError> {
    if call == StoreCall::Load && key_type == lore_storage::store_types::KeyType::BranchMetadata {
        return Err(StoreError::internal(
            "the local store cannot read branch metadata",
        ));
    }
    Ok(())
}

/// A writable context for the repository `id` on in-memory stores whose mutable store cannot read a
/// branch's metadata ([`refusing_branch_metadata`]), and whose remote is `remote`.
async fn context_refusing_branch_metadata(
    id: lore_revision::lore::RepositoryId,
    remote: lore_revision::repository::RemoteState,
) -> Arc<RepositoryContext> {
    crate::refusal::context_with_remote_over(id, remote, |mutable| {
        HookedStore::wrap(
            mutable,
            |call, _key, key_type| refusing_branch_metadata(call, key_type),
            None,
        )
    })
    .await
}

/// A write that failed with `Cancelled` is kept as the failure without a warning, and answered as
/// cancelled, where a write that failed otherwise is warned of.
#[tokio::test]
async fn a_write_that_failed_as_cancelled_is_kept_without_a_warning() {
    let modified_times = lore_revision::state::RecordedModifiedTimes::default();
    let mut failure = None;

    let ((cancelled, failed), warnings) = crate::helper::warned(async {
        (
            record_write(
                Ok(Err(CloneError::from(lore_base::error::Cancelled))),
                &modified_times,
                &mut failure,
            ),
            record_write(
                Ok(Err(CloneError::internal("the write fails"))),
                &modified_times,
                &mut None,
            ),
        )
    })
    .await;

    assert!(cancelled);
    assert!(!failed);
    assert!(failure.is_some_and(|err| err.is_cancelled()));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// Recording the cloned branch, where a cancel of the call ends the read of the branch's local
/// latest, fails with `Cancelled` and records no latest for the branch: the local store cannot
/// read the branch's metadata, so the read asks the remote, whose answer the cancel ends.
#[tokio::test]
async fn a_cancelled_read_of_the_local_latest_records_no_latest_of_the_cloned_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let id = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
            let remote = lore_transport::Connection::detached_revision(
                Vec::new(),
                Ok(()),
                id,
                Arc::new(crate::refusal::RefusingRevision::answering(
                    crate::refusal::BranchQueryAnswer::Cancelled,
                )),
            );
            let repository = context_refusing_branch_metadata(
                id,
                lore_revision::repository::RemoteState::Connected(remote),
            )
            .await;
            let cloned = BranchId::from([2; 16]);

            let stored = store_cloned_branch(
                repository.clone(),
                cloned,
                "cloned".to_string(),
                Hash::from([5; 32]),
                Hash::from([3; 32]),
            )
            .await;

            assert!(
                stored.as_ref().is_err_and(CloneError::is_cancelled),
                "{stored:?}"
            );
            assert_eq!(
                branch::load_latest_local(repository, cloned).await.ok(),
                None
            );
        })
        .await;
}

/// Recording the cloned branch, where the local store cannot read the branch's metadata, so the
/// read of the branch's latest waits for the connect to ask the remote, and a cancel of the call
/// arrives during that wait, fails with `Cancelled` and records no latest for the branch.
#[tokio::test]
async fn a_clone_cancelled_while_reading_the_latest_on_the_remote_records_no_latest() {
    let repository = context_refusing_branch_metadata(
        lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
        lore_revision::repository::RemoteState::Pending(futures::FutureExt::shared(
            futures::FutureExt::boxed(std::future::pending()),
        )),
    )
    .await;
    let cloned = BranchId::from([2; 16]);

    let (stored, sites) =
        crate::repository::repository_lock_tests::cancelled_at_its_first_wait(store_cloned_branch(
            repository.clone(),
            cloned,
            "cloned".to_string(),
            Hash::from([5; 32]),
            Hash::from([3; 32]),
        ))
        .await;

    assert!(
        stored.as_ref().is_err_and(CloneError::is_cancelled),
        "{stored:?}"
    );
    assert!(
        sites.iter().all(|site| site
            .file()
            .replace('\\', "/")
            .ends_with("lore-revision/src/repository.rs")),
        "the cancel stops the wait for the connect, {sites:?}"
    );
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_eq!(
                branch::load_latest_local(repository, cloned).await.ok(),
                None
            );
        })
        .await;
}

/// A call that clones bare and is cancelled once its tail has started, while its task that stores
/// the cloned branch's records waits for the remote's revision service to connect so it can read
/// the branch's latest there, as the local store cannot read the branch's metadata, still stores
/// the branch's latest and succeeds: the tail takes no cancel, so the task's wait goes on until the
/// service connects. The cancel lands as the call writes the instance's anchor; the service
/// connects only once every task that was waiting has had a turn since the cancel.
#[tokio::test]
async fn a_clone_cancelled_in_its_tail_records_the_branch_and_succeeds() {
    let root = TempDir::new("clone-cancelled-in-its-tail-");
    let cancellation = lore_revision::runtime::Cancellation::new();
    LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(cancellation.clone()),
            async {
                let anchor_branch_key = Arc::new(std::sync::OnceLock::<Hash>::new());
                let at_anchor = anchor_branch_key.clone();
                let in_tail = cancellation.clone();
                let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                    .await
                    .expect("in-memory stores should be creatable");
                let mutable: Arc<dyn lore_storage::MutableStore> = HookedStore::wrap(
                    mutable,
                    move |call, key, key_type| {
                        refusing_branch_metadata(call, key_type)?;
                        if call == StoreCall::Store && at_anchor.get() == Some(&key) {
                            in_tail.cancel();
                        }
                        Ok(())
                    },
                    None,
                );
                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(immutable, mutable).with_path(root.path()),
                    )
                    .with_write_token(
                        lore_revision::repository::RepositoryWriteToken::acquire(root.path()).await,
                    ),
                );
                let (key, _) = lore_revision::instance::anchor_key(
                    repository.salt(),
                    lore_revision::instance::ANCHOR_CURRENT_BRANCH,
                    repository.instance_id,
                );
                anchor_branch_key.set(key).expect("the key is set once");
                let held = Arc::new(
                    lore_transport::test_util::held_protocol::HeldProtocol::holding_revision(
                        || {
                            Arc::new(crate::refusal::RefusingRevision::answering(
                                crate::refusal::BranchQueryAnswer::KnownThenCancelled(
                                    Hash::from_u64(0xB7),
                                ),
                            ))
                        },
                    ),
                );
                let remote = crate::refusal::connected(held.clone(), repository.id).await;
                let released = held.clone();
                let cancelled = cancellation.child_token();
                let releasing = lore_spawn!(async move {
                    cancelled.cancelled().await;
                    for _ in 0..64 {
                        tokio::task::yield_now().await;
                    }
                    released.release();
                });
                let mut metadata = lore_revision::metadata::Metadata::new();
                metadata
                    .set_branch(failing_start_branch())
                    .expect("the metadata holds the branch");
                metadata
                    .set_string(branch::NAME, "cloned")
                    .expect("the metadata holds the name");
                let metadata_hash = metadata
                    .serialize_local(repository.clone())
                    .await
                    .expect("the branch's metadata is stored");
                let state = State::new();
                state
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        file_node(b"cloned"),
                        "cloned.txt",
                    )
                    .await
                    .expect("the file is added");
                let revision = state
                    .serialize(
                        repository.clone(),
                        repository.try_write_token().expect("a write token"),
                    )
                    .await
                    .expect("the revision's state is stored");
                let mut repository_path_guard = RepositoryCloneGuard::new(root.path(), false);
                let mut dot_directory_guard = RepositoryCloneGuard::new(root.path(), false);

                let result = clone_into(
                    repository.clone(),
                    crate::helper::write_token(&repository),
                    remote.0.clone(),
                    failing_start_branch(),
                    Ok(Some(branch::BranchStatus {
                        id: failing_start_branch(),
                        latest: revision,
                        metadata: metadata_hash,
                        ..branch::BranchStatus::default()
                    })),
                    root.path(),
                    None,
                    None,
                    None,
                    Arc::new(CloneOptions {
                        bare: true,
                        ..CloneOptions::default()
                    }),
                    &mut repository_path_guard,
                    &mut dot_directory_guard,
                )
                .await;
                releasing.await.expect("the release ends");

                assert!(cancellation.is_cancelled(), "the call is cancelled");
                assert!(result.is_ok(), "cloning succeeds, {result:?}");
                assert_eq!(
                    branch::load_latest_local(repository.clone(), failing_start_branch())
                        .await
                        .ok(),
                    Some(revision),
                    "the branch's latest is recorded"
                );
                assert_eq!(
                    lore_revision::instance::load_current_anchor_boxed(&repository)
                        .await
                        .ok(),
                    Some((revision, failing_start_branch())),
                    "the anchor names the branch and revision"
                );
            },
        )
        .await;
}

/// Copies the directory `from` to `to`, files and directories alike.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).expect("make the copy");
    for entry in std::fs::read_dir(from).expect("list the directory") {
        let entry = entry.expect("read an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("stat an entry").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a file");
        }
    }
}

/// A clone or create at the path of a registered virtual instance, here one whose checkout is gone
/// and whose external directory names FUSE, is refused with `InvalidArguments` before anything is
/// written at the path. A write-mode open of an unregistered instance there registers nothing,
/// and the virtual instance stays registered.
#[tokio::test]
async fn creating_at_a_registered_virtual_instance_path_is_refused_and_writes_nothing() {
    use lore_revision::global::external_dir::external_dir_for_instance;
    use lore_revision::global::external_dir::resolve::resolve;
    use lore_revision::instance::InstanceId;
    use lore_revision::instance::instance_key;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository::DOT_LORE;
    use lore_revision::repository::INSTANCE;
    use lore_revision::repository::RepositoryAccess;
    use lore_revision::repository::RepositoryConfig;
    use lore_revision::repository::RepositoryWriteToken;
    use lore_revision::repository::SharedStoreToUseConfig;
    use lore_revision::repository::create_local;
    use lore_revision::repository::load_and_connect_with_token;

    let global = TempDir::new("lore-clone-virtual-path-global-");
    let shared = TempDir::new("lore-clone-virtual-path-store-");
    let parent = TempDir::new("lore-clone-virtual-path-");
    let held = TempDir::new("lore-clone-virtual-path-held-");
    LORE_CONTEXT
        .scope(crate::helper::execution_in(global.path()), async {
            let path = parent.path().join("instance");
            std::fs::create_dir(&path).expect("make the instance path");
            let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
            let config = RepositoryConfig {
                remote_url: Some("lore://127.0.0.1:1/virtual-path".to_owned()),
                shared_store_to_use: Some(SharedStoreToUseConfig {
                    use_shared_store: Some(true),
                    shared_store_path: Some(shared.path().display().to_string()),
                }),
                ..Default::default()
            };
            let create = |config: RepositoryConfig| {
                let path = path.clone();
                async move {
                    let token = RepositoryWriteToken::acquire(&path).await;
                    create_local(
                        &path,
                        &token,
                        repository_id,
                        BranchId::from(uuid::Uuid::now_v7()),
                        branch::DEFAULT_DEFAULT_NAME.to_string(),
                        config,
                        false,
                    )
                    .await
                }
            };
            let virtual_instance = create(config.clone()).await.expect("create the instance");
            let virtual_id = virtual_instance.instance_id;
            drop(virtual_instance);
            copy_tree(&path.join(DOT_LORE), held.path());
            std::fs::remove_dir_all(path.join(DOT_LORE)).expect("leave an empty mount point");
            let state = resolve().expect("resolve the external root");
            let dot_lore = external_dir_for_instance(&state, virtual_id)
                .expect("the external directory")
                .join(lore_revision::repository::DOT_LORE);
            std::fs::create_dir_all(&dot_lore).expect("make the external directory");
            std::fs::write(
                dot_lore.join("config.toml"),
                b"[vfs]\nvfs_type = \"Fuse\"\n",
            )
            .expect("write the config");

            let refused = create(config).await;

            match refused {
                Err(error) => assert!(error.is_invalid_arguments(), "{error}"),
                Ok(_) => panic!("creating at a virtual instance's path is refused"),
            }
            assert_eq!(
                std::fs::read_dir(&path).expect("list the path").count(),
                0,
                "nothing is written at the path"
            );

            copy_tree(held.path(), &path.join(DOT_LORE));
            let unregistered = InstanceId::generate();
            std::fs::write(path.join(DOT_LORE).join(INSTANCE), unregistered.data())
                .expect("give the checkout an unregistered instance");
            let token = RepositoryWriteToken::acquire(&path).await;
            let opened =
                load_and_connect_with_token(&path, RepositoryAccess::ReadWrite, Some(token))
                    .await
                    .expect("the open goes ahead");
            let registered = |instance_id| {
                let opened = opened.clone();
                async move {
                    let (key, key_type) = instance_key(opened.salt(), instance_id);
                    opened
                        .read_mutable_store()
                        .load(opened.id, key, key_type)
                        .await
                        .is_ok_and(|registration| !registration.is_zero())
                }
            };
            assert!(
                !registered(unregistered).await,
                "the open registers nothing"
            );
            assert!(
                registered(virtual_id).await,
                "the virtual instance stays registered"
            );
        })
        .await;
}

/// A creation over a shared store that already exists opens each of its stores once, registers the
/// new instance in it, and leaves the instances registered before it.
#[tokio::test]
async fn creating_over_an_existing_shared_store_opens_it_once_and_registers_the_instance() {
    use lore_revision::instance::instance_key;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository::RepositoryConfig;
    use lore_revision::repository::RepositoryWriteToken;
    use lore_revision::repository::SharedStoreToUseConfig;
    use lore_revision::repository::create_local;
    use lore_revision::repository::store_opens::count_opens_in;
    use lore_revision::repository::store_opens::opens_in;
    use lore_revision::shared_store::get_shared_store_path_for_repo;

    let global = TempDir::new("lore-create-shared-global-");
    let shared = TempDir::new("lore-create-shared-store-");
    let parent = TempDir::new("lore-create-shared-");
    LORE_CONTEXT
        .scope(crate::helper::execution_in(global.path()), async {
            let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
            let config = RepositoryConfig {
                remote_url: Some("lore://127.0.0.1:1/create-shared".to_owned()),
                shared_store_to_use: Some(SharedStoreToUseConfig {
                    use_shared_store: Some(true),
                    shared_store_path: Some(shared.path().display().to_string()),
                }),
                ..Default::default()
            };
            let create = |name: &str| {
                let path = parent.path().join(name);
                let config = config.clone();
                async move {
                    let token = RepositoryWriteToken::acquire(&path).await;
                    create_local(
                        &path,
                        &token,
                        repository_id,
                        BranchId::from(uuid::Uuid::now_v7()),
                        branch::DEFAULT_DEFAULT_NAME.to_string(),
                        config,
                        false,
                    )
                    .await
                    .expect("create the instance")
                }
            };
            let first = create("first").await;
            let first_id = first.instance_id;
            drop(first);
            let store = get_shared_store_path_for_repo(&config)
                .await
                .expect("find the shared store")
                .expect("the shared store exists");
            count_opens_in(&store);
            let before = opens_in(&store);
            assert_eq!(
                before,
                Default::default(),
                "the first creation's opens, made before the store was named, are not counted"
            );

            let second = create("second").await;

            let after = opens_in(&store);
            assert_eq!(
                (
                    after.immutable - before.immutable,
                    after.mutable - before.mutable
                ),
                (1, 1),
                "the creation opens each store once"
            );

            for instance_id in [first_id, second.instance_id] {
                let (key, key_type) = instance_key(second.salt(), instance_id);
                let registration = second
                    .read_mutable_store()
                    .load(second.id, key, key_type)
                    .await
                    .expect("the instance is registered");
                assert!(!registration.is_zero());
            }
        })
        .await;
}

/// The remote of the repositories [`create_instance`] creates.
const CREATE_INSTANCE_REMOTE: &str = "lore://127.0.0.1:1/create-instance";

/// The config of a repository of [`CREATE_INSTANCE_REMOTE`] over the shared store in `base`, or in
/// the default location where `base` is `None`.
fn create_instance_config(base: Option<&Path>) -> lore_revision::repository::RepositoryConfig {
    use lore_revision::repository::RepositoryConfig;
    use lore_revision::repository::SharedStoreToUseConfig;

    RepositoryConfig {
        remote_url: Some(CREATE_INSTANCE_REMOTE.to_owned()),
        shared_store_to_use: Some(SharedStoreToUseConfig {
            use_shared_store: Some(true),
            shared_store_path: base.map(|base| base.display().to_string()),
        }),
        ..Default::default()
    }
}

/// Creates an instance of a new repository with `config` at `path`, with its stores in memory
/// where `no_tracking`.
async fn create_instance_with(
    path: &Path,
    config: lore_revision::repository::RepositoryConfig,
    no_tracking: bool,
) -> Result<Arc<RepositoryContext>, lore_revision::repository::RepositoryError> {
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository::RepositoryWriteToken;
    use lore_revision::repository::create_local;

    let token = RepositoryWriteToken::acquire(path).await;
    create_local(
        path,
        &token,
        RepositoryId::from(uuid::Uuid::now_v7()),
        BranchId::from(uuid::Uuid::now_v7()),
        branch::DEFAULT_DEFAULT_NAME.to_string(),
        config,
        no_tracking,
    )
    .await
}

/// Creates an instance of a new repository at `path`, over the shared store in `base`, with its
/// stores in memory where `no_tracking`.
async fn create_instance(
    path: &Path,
    base: &Path,
    no_tracking: bool,
) -> Result<Arc<RepositoryContext>, lore_revision::repository::RepositoryError> {
    create_instance_with(path, create_instance_config(Some(base)), no_tracking).await
}

/// A creation whose shared store is missing and can't be made, here under a base that is a file,
/// fails with `Internal`, the error of the store's making, before it writes anything at its path.
/// The same creation over a base that is a directory succeeds.
#[tokio::test]
async fn creating_over_a_shared_store_that_cant_be_made_writes_nothing() {
    use lore_base::test_util::TempFile;

    let global = TempDir::new("lore-create-unmade-store-global-");
    let not_a_directory = TempFile::with_contents("lore-create-unmade-store-", b"");
    let directory = TempDir::new("lore-create-unmade-store-base-");
    let parent = TempDir::new("lore-create-unmade-store-");
    LORE_CONTEXT
        .scope(crate::helper::execution_in(global.path()), async {
            let refused = parent.path().join("refused");
            let created = parent.path().join("created");

            let outcome = create_instance(&refused, not_a_directory.path(), false).await;

            match outcome {
                Err(error) => assert!(error.is_internal(), "{error:?}"),
                Ok(_) => panic!("the creation fails"),
            }
            assert!(!refused.exists(), "nothing is written at the path");
            create_instance(&created, directory.path(), false)
                .await
                .expect("the creation over a directory succeeds");
        })
        .await;
}

/// A creation with its stores in memory, through `no_tracking` or through the call's
/// `in_memory`, makes no shared store, even one its config names that does not exist.
#[tokio::test]
async fn creating_with_stores_in_memory_makes_no_shared_store() {
    for no_tracking in [true, false] {
        let global = TempDir::new("lore-create-in-memory-global-");
        let parent = TempDir::new("lore-create-in-memory-");
        let globals = LoreGlobalArgs {
            in_memory: u8::from(!no_tracking),
            ..LoreGlobalArgs::default()
        };
        LORE_CONTEXT
            .scope(
                crate::helper::execution_in_with(global.path(), globals),
                async {
                    let base = parent.path().join("store");

                    create_instance(&parent.path().join("instance"), &base, no_tracking)
                        .await
                        .expect("create the instance");

                    assert!(
                        !base.exists(),
                        "no_tracking {no_tracking}: no shared store is made"
                    );
                },
            )
            .await;
    }
}

/// A creation that makes a missing shared store in its default location, and then fails because a
/// file is at its path, leaves the store, registered and set as the remote's default store. A later
/// creation over it opens it rather than making another.
#[tokio::test]
async fn a_shared_store_a_failed_creation_made_stays_for_the_next_creation() {
    use lore_revision::global::GlobalConfig;
    use lore_revision::repository::store_opens::count_opens_in;
    use lore_revision::repository::store_opens::opens_in;
    use lore_revision::shared_store::locate_shared_store_for_repo;
    use lore_revision::shared_store::registry::SharedStoreRegistry;
    use lore_revision::util::config::SaveableConfig;
    use lore_revision::util::url::normalize_remote_url;

    let global = TempDir::new("lore-create-store-stays-global-");
    let parent = TempDir::new("lore-create-store-stays-");
    LORE_CONTEXT
        .scope(crate::helper::execution_in(global.path()), async {
            let config = create_instance_config(None);
            let file = parent.path().join("file");
            std::fs::write(&file, b"").expect("put a file at the path");

            let failed = create_instance_with(&file, config.clone(), false).await;

            match failed {
                Err(error) => assert!(error.is_internal(), "{error:?}"),
                Ok(_) => panic!("the creation at a file fails"),
            }
            let store = locate_shared_store_for_repo(&config)
                .await
                .expect("look for the shared store")
                .expect("the shared store stays");
            let registered = || async {
                SharedStoreRegistry::load()
                    .await
                    .expect("load the registry")
                    .entries()
                    .len()
            };
            assert_eq!(registered().await, 1, "the store is registered");
            let global_config = GlobalConfig::load().await.expect("load the global config");
            assert!(
                global_config
                    .all_default_shared_stores()
                    .any(|(remote, _)| remote.as_str()
                        == normalize_remote_url(CREATE_INSTANCE_REMOTE)),
                "the store is the remote's default"
            );
            count_opens_in(&store);
            let before = opens_in(&store);

            create_instance_with(&parent.path().join("instance"), config, false)
                .await
                .expect("create over the store");

            let after = opens_in(&store);
            assert_eq!(
                (
                    after.immutable - before.immutable,
                    after.mutable - before.mutable
                ),
                (1, 1),
                "the creation opens the store"
            );
            assert_eq!(registered().await, 1, "no other store is made");
        })
        .await;
}

/// A creation refuses a path whose Lore directory holds a mutable store of its own with `Internal`,
/// whether its shared store exists or is missing. Either way the store exists afterwards, and the
/// Lore directory holds the instance's id, instance and records files beside the mutable store.
#[tokio::test]
async fn a_local_mutable_store_is_refused_alike_over_an_existing_and_a_missing_shared_store() {
    use lore_revision::records::RECORDS_DIR;
    use lore_revision::repository::DOT_LORE;
    use lore_revision::repository::ID;
    use lore_revision::repository::INSTANCE;
    use lore_revision::shared_store::SHARED_STORE_DIR;
    use lore_revision::shared_store::shared_store_subdir_for_remote;

    for store_exists in [true, false] {
        let global = TempDir::new("lore-create-refused-mutable-global-");
        let base = TempDir::new("lore-create-refused-mutable-store-");
        let parent = TempDir::new("lore-create-refused-mutable-");
        LORE_CONTEXT
            .scope(crate::helper::execution_in(global.path()), async {
                if store_exists {
                    drop(
                        create_instance(&parent.path().join("first"), base.path(), false)
                            .await
                            .expect("create the shared store's first instance"),
                    );
                }
                let path = parent.path().join("second");
                std::fs::create_dir_all(path.join(DOT_LORE).join("mutable"))
                    .expect("make a local mutable store");

                let outcome = create_instance(&path, base.path(), false).await;

                match outcome {
                    Err(error) => assert!(error.is_internal(), "{store_exists}: {error:?}"),
                    Ok(_) => panic!("{store_exists}: a local mutable store is refused"),
                }
                let store = base
                    .path()
                    .join(shared_store_subdir_for_remote(CREATE_INSTANCE_REMOTE))
                    .join(SHARED_STORE_DIR);
                assert!(store.is_dir(), "{store_exists}: the shared store exists");
                let mut left: Vec<String> = std::fs::read_dir(path.join(DOT_LORE))
                    .expect("list the Lore directory")
                    .map(|entry| {
                        entry
                            .expect("read an entry")
                            .file_name()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                left.sort();
                assert_eq!(
                    left,
                    [ID, INSTANCE, "mutable", RECORDS_DIR],
                    "{store_exists}: what the Lore directory holds"
                );
            })
            .await;
    }
}

/// A failed flush at the end of a clone fails a clone that holds back its stores' background
/// index writes, and only warns for any other clone.
#[tokio::test]
async fn a_failed_end_of_clone_flush_fails_only_a_clone_holding_back_its_index_writes() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for held_back in [true, false] {
                let failed = Err(lore_revision::repository::RepositoryError::internal(
                    "the flush failed",
                ));
                assert_eq!(
                    clone_flush_result(failed, held_back).is_err(),
                    held_back,
                    "held back {held_back}: the clone's outcome of a failed flush"
                );
                assert!(clone_flush_result(Ok(()), held_back).is_ok());
            }
        })
        .await;
}

/// Runs a clone that holds back its stores' background index writes, with flushes that sync, from
/// the point it has opened its instance: an instance with an index write held back and a write to
/// its mutable store not yet flushed. Its fetch of the branch ends in `prefetched_branch`, it
/// reaches no remote, and where `flush_fails`, its write of what it held back fails at its
/// packfile sync. Returns the clone's outcome, whether that packfile sync ran, and whether the
/// mutable store's write is on disk once the clone has returned and its instance is closed.
async fn clone_failing_after_holding_back(
    prefetched_branch: Result<Option<branch::BranchStatus>, CloneError>,
    flush_fails: bool,
) -> (Result<(), CloneError>, bool, bool) {
    let root = TempDir::new("clone-held-back-failing-");
    let globals = LoreGlobalArgs {
        no_background_flush: 1,
        sync_data: 1,
        ..LoreGlobalArgs::default()
    };
    LORE_CONTEXT
        .scope(test_execution_with(globals), async {
            let repository = context_with_unflushed_writes(root.path(), true).await;
            let partition = repository.id;
            let mut repository_path_guard = RepositoryCloneGuard::new(root.path(), false);
            let mut dot_directory_guard = RepositoryCloneGuard::new(root.path(), false);
            fail_packfile_syncs(usize::from(flush_fails));

            let result = clone_into(
                repository.clone(),
                crate::helper::write_token(&repository),
                lore_transport::Connection::detached(Vec::new()),
                BranchId::default(),
                prefetched_branch,
                root.path(),
                None,
                None,
                None,
                Arc::new(CloneOptions::default()),
                &mut repository_path_guard,
                &mut dot_directory_guard,
            )
            .await;
            let result = clone_writing_held_back(&repository, result).await;
            drop(repository);

            let synced = flush_fails && packfile_sync_failures_left() == 0;
            fail_packfile_syncs(0);
            let written = load_from_disk(root.path(), partition)
                .await
                .is_ok_and(|value| value == Hash::from_u64(0xE6));
            (result, synced, written)
        })
        .await
}

/// A clone holding back its stores' background index writes whose fetch of the branch fails, after
/// its instance is open, writes what it held back before it returns, and returns the fetch's
/// error, also where that write fails.
#[tokio::test]
async fn a_clone_whose_branch_fetch_fails_writes_what_it_held_back_before_returning() {
    for flush_fails in [false, true] {
        let fetch_failed = Err(CloneError::from(BranchNotFound {
            branch: "the cloned branch".to_owned(),
        }));

        let (result, synced, written) =
            clone_failing_after_holding_back(fetch_failed, flush_fails).await;

        assert!(
            result.as_ref().is_err_and(CloneError::is_branch_not_found),
            "flush fails {flush_fails}: the clone returns the fetch's error, {result:?}"
        );
        if flush_fails {
            assert!(
                synced,
                "the clone writes what it held back before it returns"
            );
        } else {
            assert!(
                written,
                "the clone writes what it held back before it returns"
            );
        }
    }
}

/// A clone holding back its stores' background index writes that fails to load the state of the
/// revision it clones, as it reaches no remote, writes what it held back before it returns, and
/// fails, also where that write fails.
#[tokio::test]
async fn a_clone_whose_state_load_fails_writes_what_it_held_back_before_returning() {
    for flush_fails in [false, true] {
        let branch = branch::BranchStatus {
            latest: Hash::from_u64(0x5EED),
            metadata: Hash::from_u64(0x5EEE),
            ..branch::BranchStatus::default()
        };

        let (result, synced, written) =
            clone_failing_after_holding_back(Ok(Some(branch)), flush_fails).await;

        assert!(
            result.is_err(),
            "flush fails {flush_fails}: the clone fails, {result:?}"
        );
        if flush_fails {
            assert!(
                synced,
                "the clone writes what it held back before it returns"
            );
        } else {
            assert!(
                written,
                "the clone writes what it held back before it returns"
            );
        }
    }
}

/// The options of cloning over a shared store.
fn cloning_over_a_shared_store() -> CloneOptions {
    CloneOptions {
        shared_store_options: Some(SharedStoreToUseConfig {
            use_shared_store: Some(true),
            ..SharedStoreToUseConfig::default()
        }),
        ..CloneOptions::default()
    }
}

/// Cloning over a shared store that fails once it has started to remove the store's lost instance
/// registrations returns only once that removal has ended: the lost registration is gone. Cloning
/// is refused a dependency set onto a provider holding its state before it awaits anything, so on
/// one thread the removal first runs as cloning waits for it.
#[tokio::test]
async fn cloning_that_fails_returns_once_its_removal_of_lost_registrations_has_ended() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let root = TempDir::new("clone-fails-while-pruning-");
            let repository = working_tree_repository_over(
                root.path(),
                Filter::default(),
                Some(Arc::new(TestFilesystemProvider::holding_state())),
            )
            .await;
            let lost = InstanceId::generate();
            store_registration_key(
                &repository.mutable_store,
                repository.id,
                lost,
                Hash::hash_buffer(b"a registration blob the store doesn't hold"),
            )
            .await;
            let mut repository_path_guard = RepositoryCloneGuard::new(root.path(), false);
            let mut dot_directory_guard = RepositoryCloneGuard::new(root.path(), false);

            let result = clone_into(
                repository.clone(),
                crate::helper::write_token(&repository),
                lore_transport::Connection::detached(Vec::new()),
                BranchId::default(),
                Ok(Some(branch::BranchStatus {
                    latest: Hash::from_u64(0x5EED),
                    metadata: Hash::from_u64(0x5EEE),
                    ..branch::BranchStatus::default()
                })),
                root.path(),
                None,
                None,
                None,
                Arc::new(CloneOptions {
                    root_files: vec!["a.txt".to_string()],
                    ..cloning_over_a_shared_store()
                }),
                &mut repository_path_guard,
                &mut dot_directory_guard,
            )
            .await;

            assert!(
                result.as_ref().is_err_and(CloneError::is_invalid_arguments),
                "cloning is refused, {result:?}"
            );
            let (key, key_type) = instance_key(SALT_LORE, lost);
            let registration = repository
                .mutable_store
                .clone()
                .load(repository.id, key, key_type)
                .await
                .unwrap_or_default();
            assert!(
                registration.is_zero(),
                "the removal of lost registrations ran to its end before cloning returned"
            );
        })
        .await;
}

/// Runs cloning of `revision` into a new instance, where the branch's metadata is a blob of the
/// instance that is not metadata, from a remote that serves what `source` stores and holds the
/// first get of the revision's state until this function sees that get asked. Returns the outcome
/// of cloning and the remote.
async fn clone_with_invalid_metadata(
    source: &Arc<RepositoryContext>,
    revision: Hash,
) -> (Result<(), CloneError>, Arc<ServingStorage>) {
    let released = Arc::new(tokio::sync::Notify::new());
    let remote = serving_remote(source, Serving::holding(revision, released.clone()));
    let root = TempDir::new("clone-metadata-fails-");
    let repository = working_tree_repository(root.path()).await;
    let not_metadata = lore_revision::immutable::write(
        repository.clone(),
        Context::default(),
        Bytes::from_static(b"not the metadata of a branch"),
        WriteOptions::default().no_remote_write(),
    )
    .await
    .expect("the blob is stored")
    .hash;
    let mut repository_path_guard = RepositoryCloneGuard::new(root.path(), false);
    let mut dot_directory_guard = RepositoryCloneGuard::new(root.path(), false);
    let token = crate::helper::write_token(&repository).share();
    let mut cloning = Box::pin(clone_into(
        repository,
        &token,
        lore_transport::Connection::detached(vec![remote.clone()]),
        BranchId::default(),
        Ok(Some(branch::BranchStatus {
            latest: revision,
            metadata: not_metadata,
            ..branch::BranchStatus::default()
        })),
        root.path(),
        None,
        None,
        None,
        Arc::new(CloneOptions::default()),
        &mut repository_path_guard,
        &mut dot_directory_guard,
    ));
    let state_asked = || remote.asked().iter().any(|asked| asked.hash == revision);

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Poll::Ready(result) = futures::poll!(cloning.as_mut()) {
                return result;
            }
            if state_asked() {
                released.notify_one();
                return cloning.as_mut().await;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cloning returns");
    (result, remote)
}

/// Cloning whose load of the branch's metadata fails while its load of the revision's state waits
/// for the remote returns only once the state's load has ended: the remote has served the state's
/// get by the time cloning returns.
#[tokio::test]
async fn cloning_whose_metadata_load_fails_returns_once_its_state_load_has_ended() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let source_root = TempDir::new("clone-metadata-fails-source-");
            let source = working_tree_repository(source_root.path()).await;
            let state = State::new();
            state
                .node_add(
                    source.clone(),
                    ROOT_NODE,
                    file_node(b"cloned"),
                    "cloned.txt",
                )
                .await
                .expect("the file is added");
            let revision = state
                .serialize(
                    source.clone(),
                    source.try_write_token().expect("a write token"),
                )
                .await
                .expect("the revision's state is stored");

            let (result, remote) = clone_with_invalid_metadata(&source, revision).await;

            assert!(
                result.as_ref().is_err_and(CloneError::is_internal),
                "cloning fails at the metadata, which isn't metadata, {result:?}"
            );
            let state_get = remote
                .asked()
                .into_iter()
                .find(|asked| asked.hash == revision);
            assert!(
                state_get.is_some_and(|address| remote.bytes_of(address) > 0),
                "the state's load ran to its end before cloning returned"
            );
        })
        .await;
}

/// Cloning whose loads of the revision's state and of the branch's metadata both fail reports the
/// state's failure, though the metadata's load failed first: the remote holds no state.
#[tokio::test]
async fn cloning_whose_state_and_metadata_loads_fail_reports_the_state_load_failure() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let source_root = TempDir::new("clone-state-and-metadata-fail-source-");
            let source = working_tree_repository(source_root.path()).await;

            let (result, _) = clone_with_invalid_metadata(&source, Hash::from_u64(0x5EED)).await;

            assert!(
                result.as_ref().is_err_and(CloneError::is_not_found),
                "cloning reports the state's failure, {result:?}"
            );
        })
        .await;
}

/// Cloning over a shared store whose file operation fails to start returns only once its removal
/// of the store's lost instance registrations has ended. The removal is held once it has removed
/// the lost registration until cloning has flushed the instance's stores, and has flushed them in
/// its turn by the time cloning returns.
#[tokio::test]
async fn cloning_that_fails_to_start_returns_once_its_removal_of_lost_registrations_has_ended() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let root = TempDir::new("clone-fails-to-start-while-pruning-");
            let armed = Arc::new(AtomicBool::new(false));
            let flushes = Arc::new(AtomicUsize::new(0));
            let flushed = Arc::new(tokio::sync::Notify::new());
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores should be creatable");
            let holding = (armed.clone(), flushed.clone());
            let counting = (armed.clone(), flushes.clone(), flushed.clone());
            let mutable: Arc<dyn lore_storage::MutableStore> = HookedStore::wrap_flushing(
                mutable,
                |_, _, _| Ok(()),
                answered(move |_, _, call, _, key_type| {
                    let (armed, flushed) = holding.clone();
                    async move {
                        if armed.load(Ordering::Acquire)
                            && call == StoreCall::CompareAndSwap
                            && key_type == KeyType::Instance
                        {
                            flushed.notified().await;
                        }
                        Ok(())
                    }
                }),
                move || {
                    let (armed, flushes, flushed) = &counting;
                    if armed.load(Ordering::Acquire) {
                        flushes.fetch_add(1, Ordering::AcqRel);
                        flushed.notify_one();
                    }
                },
            );
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(immutable, mutable)
                        .with_path(root.path())
                        .with_filesystem_provider(
                            Arc::new(TestFilesystemProvider::failing_begin()),
                        ),
                )
                .with_write_token(
                    lore_revision::repository::RepositoryWriteToken::acquire(root.path()).await,
                ),
            );
            store_registration_key(
                &repository.mutable_store,
                repository.id,
                InstanceId::generate(),
                Hash::hash_buffer(b"a registration blob the store doesn't hold"),
            )
            .await;

            let (result, _, _) = clone_with_failing_start(
                &repository,
                root.path(),
                cloning_over_a_shared_store(),
                || armed.store(true, Ordering::Release),
            )
            .await;
            let flushed_on_return = flushes.load(Ordering::Acquire);

            assert!(
                result.as_ref().is_err_and(CloneError::is_internal),
                "cloning returns the error of its file operation's start, {result:?}"
            );
            assert_eq!(
                flushed_on_return, 2,
                "cloning flushed, and then the removal it waited for flushed"
            );
        })
        .await;
}

/// What [`clone_failing_to_start`] observes.
struct FailedStart {
    /// The clone's outcome.
    result: Result<(), CloneError>,
    /// How many times the clone began its file operation.
    begun: usize,
    /// The branch's metadata, name and latest revision as the instance holds them once the clone
    /// has returned.
    held: (Option<Hash>, Option<BranchId>, Option<Hash>),
    /// The branch's metadata and revision as the test wrote them.
    written: (Hash, Hash),
}

/// The branch [`clone_with_failing_start`] clones.
fn failing_start_branch() -> BranchId {
    BranchId::from([2; 16])
}

/// Runs cloning with `options`, from the point it has opened its instance `repository` at `root`,
/// of a branch whose metadata, with the name `cloned`, and revision are in the instance's stores,
/// where the file operation of cloning fails to start. `before_clone` runs once the branch is
/// written and before cloning starts. Returns the outcome of cloning and the branch's metadata and
/// revision as written.
///
/// Nothing cloning awaits before its file operation fails yields on in-memory stores, so on a test
/// running on one thread the task that records the branch runs only once cloning awaits it.
async fn clone_with_failing_start(
    repository: &Arc<RepositoryContext>,
    root: &Path,
    options: CloneOptions,
    before_clone: impl FnOnce(),
) -> (Result<(), CloneError>, Hash, Hash) {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata
        .set_branch(failing_start_branch())
        .expect("the metadata holds the branch");
    metadata
        .set_string(branch::NAME, "cloned")
        .expect("the metadata holds the name");
    let metadata_hash = metadata
        .serialize_local(repository.clone())
        .await
        .expect("the branch's metadata is stored");
    let state = State::new();
    state
        .node_add(
            repository.clone(),
            ROOT_NODE,
            file_node(b"cloned"),
            "cloned.txt",
        )
        .await
        .expect("the file is added");
    let revision = state
        .serialize(
            repository.clone(),
            repository.try_write_token().expect("a write token"),
        )
        .await
        .expect("the revision's state is stored");
    let mut repository_path_guard = RepositoryCloneGuard::new(root, false);
    let mut dot_directory_guard = RepositoryCloneGuard::new(root, false);
    before_clone();

    let result = clone_into(
        repository.clone(),
        crate::helper::write_token(repository),
        lore_transport::Connection::detached(Vec::new()),
        failing_start_branch(),
        Ok(Some(branch::BranchStatus {
            id: failing_start_branch(),
            latest: revision,
            metadata: metadata_hash,
            ..branch::BranchStatus::default()
        })),
        root,
        None,
        None,
        None,
        Arc::new(options),
        &mut repository_path_guard,
        &mut dot_directory_guard,
    )
    .await;
    (result, metadata_hash, revision)
}

/// The metadata of [`failing_start_branch`], the branch named `cloned` and its latest revision as
/// `repository` holds them.
async fn held_failing_start_branch(
    repository: Arc<RepositoryContext>,
) -> (Option<Hash>, Option<BranchId>, Option<Hash>) {
    (
        branch::metadata_hash(repository.clone(), failing_start_branch())
            .await
            .ok(),
        branch::load_name_to_id_local(repository.clone(), "cloned")
            .await
            .ok(),
        branch::load_latest_local(repository, failing_start_branch())
            .await
            .ok(),
    )
}

/// Runs [`clone_with_failing_start`] on an instance with in-memory stores, where each write to the
/// instance's mutable store fails as well where `store_fails`, and returns what it observes.
async fn clone_failing_to_start(store_fails: bool) -> FailedStart {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let root = TempDir::new("clone-operation-fails-to-start-");
            let provider = Arc::new(TestFilesystemProvider::failing_begin());
            let failing = Arc::new(AtomicBool::new(false));
            let failing_writes = failing.clone();
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores should be creatable");
            let mutable: Arc<dyn lore_storage::MutableStore> = HookedStore::wrap(
                mutable,
                move |call, _key, _key_type| {
                    if call != StoreCall::Load && failing_writes.load(Ordering::Acquire) {
                        return Err(StoreError::from(AddressNotFound { address: [0; 48] }));
                    }
                    Ok(())
                },
                None,
            );
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(immutable, mutable)
                        .with_path(root.path())
                        .with_filesystem_provider(provider.clone()),
                )
                .with_write_token(
                    lore_revision::repository::RepositoryWriteToken::acquire(root.path()).await,
                ),
            );

            let (result, metadata, revision) =
                clone_with_failing_start(&repository, root.path(), CloneOptions::default(), || {
                    failing.store(store_fails, Ordering::Release);
                })
                .await;

            FailedStart {
                result,
                begun: provider.begin_count.load(Ordering::Acquire),
                held: held_failing_start_branch(repository).await,
                written: (metadata, revision),
            }
        })
        .await
}

/// A clone whose file operation fails to start returns that failure, the error of the start and
/// not of the record of its branch, once it has recorded its branch in the instance: the branch's
/// metadata, its name and its latest revision. Where the record fails, the clone returns the same
/// failure, without the branch.
#[tokio::test]
async fn a_clone_whose_file_operation_fails_to_start_records_its_branch_before_returning() {
    for store_fails in [false, true] {
        let FailedStart {
            result,
            begun,
            held,
            written: (metadata, revision),
        } = clone_failing_to_start(store_fails).await;

        assert!(
            result.as_ref().is_err_and(CloneError::is_internal),
            "store fails {store_fails}: the clone returns the error of its file operation's \
             start, {result:?}"
        );
        assert_eq!(begun, 1, "store fails {store_fails}");
        let expected = if store_fails {
            (None, None, None)
        } else {
            (Some(metadata), Some(failing_start_branch()), Some(revision))
        };
        assert_eq!(held, expected, "store fails {store_fails}");
    }
}

/// A clone whose file operation fails to start writes the record of its branch to the instance's
/// stores before it returns: stores opened afresh on the instance's directory hold the branch's
/// metadata, its name and its latest revision.
#[tokio::test]
async fn a_clone_whose_file_operation_fails_to_start_writes_its_branch_to_disk() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let root = TempDir::new("clone-operation-fails-to-start-on-disk-");
            let (immutable, mutable) = disk_stores(root.path()).await;
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(immutable, mutable)
                        .with_path(root.path())
                        .with_filesystem_provider(
                            Arc::new(TestFilesystemProvider::failing_begin()),
                        ),
                )
                .with_write_token(
                    lore_revision::repository::RepositoryWriteToken::acquire(root.path()).await,
                ),
            );
            let id = repository.id;

            let (result, metadata, revision) =
                clone_with_failing_start(&repository, root.path(), CloneOptions::default(), || {})
                    .await;
            drop(repository);

            assert!(
                result.as_ref().is_err_and(CloneError::is_internal),
                "the clone returns the error of its file operation's start, {result:?}"
            );
            let (immutable, mutable) = disk_stores(root.path()).await;
            let reopened = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable, mutable)
                    .with_path(root.path())
                    .with_id(id),
            ));
            assert_eq!(
                held_failing_start_branch(reopened).await,
                (Some(metadata), Some(failing_start_branch()), Some(revision))
            );
        })
        .await;
}

/// A clone's options give the context it writes its files through direct file write where they
/// ask for it, which its reads into files then take, and leave it as the instance's config sets it
/// otherwise. The clone uploads nothing either way.
#[tokio::test]
async fn a_clone_asked_for_direct_file_write_writes_its_files_directly() {
    for direct in [false, true] {
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let repository = RepositoryContext::new(crate::helper::default_repository_creation_args(
            immutable, mutable,
        ));

        apply_clone_settings(
            &repository,
            &CloneOptions {
                direct_file_write: direct,
                ..Default::default()
            },
        );

        assert_eq!(
            lore_revision::immutable::read_options_from_repository(&repository).direct_write,
            direct
        );
        assert!(repository.disable_upload());
    }
}

/// A clone without direct file write writes a file stored as a fragment list at its own path and
/// makes no temporary file: a directory standing at the temporary path, which a write through a
/// temporary file cannot open, is left as it was.
#[tokio::test]
async fn a_clone_without_direct_file_write_writes_a_fragment_list_with_no_temporary_file() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let temp = TempDir::new("lore-clone-in-place-");
            let repository = working_tree_repository(temp.path()).await;
            apply_clone_settings(&repository, &CloneOptions::default());
            let content: Vec<u8> = (0..1024u32).map(|index| index as u8).collect();
            let node = stored_as_list(&repository, &content, 256).await;
            let temporary = temp.path().join(format!(
                "list.bin{}",
                lore_revision::repository::TEMP_FILE_EXTENSION
            ));
            std::fs::create_dir(&temporary).expect("create a directory at the temporary path");
            let ctx = CloneContext {
                operation: repository
                    .file_system()
                    .begin_operation()
                    .await
                    .expect("Starting test operation"),
                repository: repository.clone(),
                state: State::new(),
                options: Arc::default(),
                stats: Arc::default(),
                modified_times: Arc::default(),
            };
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(CloneWorkItem {
                repository: repository.clone(),
                node,
                repository_path: relative_path("list.bin"),
            })
            .expect("queue the file");
            drop(tx);

            tokio::time::timeout(std::time::Duration::from_secs(5), clone_execute(rx, ctx))
                .await
                .expect("the clone does not wait on the temporary path")
                .expect("the clone writes the file in place");

            assert_eq!(
                std::fs::read(temp.path().join("list.bin")).expect("read the cloned file"),
                content
            );
            assert_eq!(
                std::fs::read_dir(&temporary)
                    .expect("list the temporary path")
                    .count(),
                0,
                "the directory at the temporary path is left as it was"
            );
        })
        .await;
}

/// Every path below `root`, its components joined by `/` on every platform, sorted, entering no
/// `.lore` directory.
fn every_path(root: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("list") {
            let entry = entry.expect("an entry");
            let path = entry.path();
            let relative = path.strip_prefix(root).expect("below the root");
            let components: Vec<_> = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect();
            paths.push(components.join("/"));
            if entry.file_type().expect("a type").is_dir() && entry.file_name() != ".lore" {
                pending.push(path);
            }
        }
    }
    paths.sort();
    paths
}

/// Names the read path refuses, as the bytes a name table holds: no name, names a filesystem
/// resolves elsewhere, one holding a NUL, the repository's own directory, and bytes that are not
/// UTF-8.
const REFUSED_ON_READ: [&[u8]; 14] = [
    b"", b"C:", b".", b"..", b"a/b", b"a\\b", b"/", b"a.", b"a ", b"a:", b"a:$DATA", b"a\0b",
    b".lore", b"\xff",
];

/// A revision holding `dir/keep.txt` beside a file, or a directory holding a file, under each name
/// the read path refuses clones the rest: the planted node is skipped, and nothing is written for
/// it inside the working tree or beside it.
#[tokio::test]
async fn a_clone_skips_a_node_under_any_name_the_read_path_refuses() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for planted_directory in [false, true] {
                for name in REFUSED_ON_READ {
                    let scratch = TempDir::new("lore-clone-refused-name-");
                    let tree = scratch.path().join("wt");
                    std::fs::create_dir(&tree).expect("make the working tree");
                    let repository = working_tree_repository(&tree).await;
                    let empty_file = Node {
                        address: Default::default(),
                        ..file_node(b"")
                    };
                    let state = State::new();
                    let mut layout = vec![
                        ("alpha", empty_file),
                        ("dir", empty_directory_node()),
                        ("dir/keep.txt", empty_file),
                    ];
                    if planted_directory {
                        layout.push(("dir/planted", empty_directory_node()));
                        layout.push(("dir/planted/inside.txt", empty_file));
                    } else {
                        layout.push(("dir/planted", empty_file));
                    }
                    for (path, node) in layout {
                        stage_single_node(
                            repository.clone(),
                            state.clone(),
                            relative_path(path),
                            node,
                            Arc::default(),
                            None,
                            FilterMode::Full,
                        )
                        .await
                        .expect("stage the node");
                    }
                    let planted = state
                        .find_node_link(repository.clone(), "dir/planted")
                        .await
                        .expect("the placeholder resolves")
                        .node;
                    state
                        .plant_node_name_for_tests(repository.clone(), planted, name)
                        .await;
                    let ctx = CloneContext {
                        operation: repository
                            .file_system()
                            .begin_operation()
                            .await
                            .expect("an operation"),
                        repository,
                        state,
                        options: Arc::default(),
                        stats: Arc::default(),
                        modified_times: Arc::default(),
                    };
                    clone_in_path(ctx)
                        .await
                        .unwrap_or_else(|err| panic!("{name:?}: {err}"));
                    assert_eq!(
                        every_path(scratch.path()),
                        ["wt", "wt/alpha", "wt/dir", "wt/dir/keep.txt"],
                        "{name:?}"
                    );
                }
            }
        })
        .await;
}

/// The syscall pool priorities the file operations of cloning take.
mod priorities {
    use lore_io::pool::QueuedJobs;
    use lore_io::pool::queued_on_this_thread;
    use lore_io::pool::scope::Priority;
    use lore_storage::FragmentFlags;

    use super::*;
    use crate::repository::test_helpers::store_fragment;
    use crate::repository::test_helpers::stored_as_list;
    use crate::repository::test_helpers::working_tree_repository;

    /// Clones `state` into the working tree of `repository`, answering the reads and the writes
    /// this thread queued at each priority meanwhile. The test's runtime runs every task cloning
    /// spawns on this thread, so the counts take in all of them.
    async fn clone_counting(repository: Arc<RepositoryContext>, state: Arc<State>) -> QueuedJobs {
        let ctx = CloneContext {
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
        };
        let before = queued_on_this_thread();
        clone_in_path(ctx).await.expect("cloning");
        queued_on_this_thread().since(before)
    }

    /// A state holding `node` at `path`.
    async fn state_holding(
        repository: &Arc<RepositoryContext>,
        path: &str,
        node: Node,
    ) -> Arc<State> {
        let state = State::new();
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
        state
    }

    /// The writes of a file stored as a fragment list, its leaves' writes included, take high
    /// priority, and a file of one fragment is written at normal priority, a write's.
    #[tokio::test]
    async fn a_large_file_is_written_at_high_priority_and_a_small_one_at_normal() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                const LEAF: usize = 64 * 1024;
                const LEAVES: usize = 6;
                let large: Vec<u8> = (0..LEAVES * LEAF)
                    .map(|index| (index % 251) as u8)
                    .collect();
                let temp = TempDir::new("lore-clone-large-priority-");
                let repository = working_tree_repository(temp.path()).await;
                let node = stored_as_list(&repository, &large, LEAF).await;
                let state = state_holding(&repository, "large.bin", node).await;

                let writes = clone_counting(repository, state).await.writes;

                assert_eq!(
                    std::fs::read(temp.path().join("large.bin")).ok(),
                    Some(large)
                );
                assert!(
                    writes[Priority::High.index()] >= LEAVES as u64,
                    "{writes:?} writes for a file of {LEAVES} leaves"
                );

                let small = b"a file of one fragment".to_vec();
                let temp = TempDir::new("lore-clone-small-priority-");
                let repository = working_tree_repository(temp.path()).await;
                let mut node = file_node(&small);
                node.address = store_fragment(
                    &repository,
                    &small,
                    FragmentFlags::empty(),
                    small.len() as u64,
                )
                .await;
                let state = state_holding(&repository, "small.txt", node).await;

                let QueuedJobs { reads, writes } = clone_counting(repository, state).await;

                assert_eq!(
                    std::fs::read(temp.path().join("small.txt")).ok(),
                    Some(small)
                );
                assert_eq!(writes[Priority::High.index()], 0, "{writes:?}");
                assert!(writes[Priority::Normal.index()] >= 1, "{writes:?}");
                assert!(reads[Priority::High.index()] >= 1, "{reads:?}");
                assert_eq!(reads[Priority::Normal.index()], 0, "{reads:?}");
            })
            .await;
    }

    /// A revision of the empty files and the directories `entries` name, stored in an in-memory
    /// store, with the dependency of each `(file, dependency)` of `dependencies` recorded, and read
    /// back through a store that records the scope each get it answers runs in. Answers the
    /// repository, its working tree, the state read back, the scopes recorded since and the
    /// revision. The files have no content, so every get the state's walks make loads a node
    /// block, a name table or file metadata.
    async fn revision_recording_scopes(
        entries: impl IntoIterator<Item = String>,
        dependencies: &[(&str, &str)],
    ) -> (
        Arc<RepositoryContext>,
        TempDir,
        Arc<State>,
        Arc<parking_lot::Mutex<Vec<Priority>>>,
        Hash,
    ) {
        let immutable = lore_storage::local::immutable_store::create(
            None::<&str>,
            lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
            false,
            lore_storage::ImmutableStoreSettings::default(),
        )
        .await
        .expect("in-memory immutable store");
        let mutable = lore_storage::local::mutable_store::create(
            None::<&str>,
            lore_storage::MutableStoreSettings::default(),
            immutable.clone(),
        )
        .await
        .expect("in-memory mutable store");
        let temp = TempDir::new("lore-clone-walk-priority-");
        let written = Arc::new(
            RepositoryContext::new(
                default_repository_creation_args(immutable.clone(), mutable.clone())
                    .with_path(temp.path()),
            )
            .with_write_token(
                lore_revision::repository::RepositoryWriteToken::acquire(temp.path()).await,
            ),
        );
        let staged = State::new();
        for name in entries {
            let node = match name.strip_suffix('/') {
                Some(_) => empty_directory_node(),
                None => Node {
                    address: Default::default(),
                    ..file_node(b"")
                },
            };
            stage_single_node(
                written.clone(),
                staged.clone(),
                relative_path(name.trim_end_matches('/')),
                node,
                Arc::default(),
                None,
                FilterMode::empty(),
            )
            .await
            .expect("stage the node");
        }
        for (file, dependency) in dependencies {
            let mut data = lore_revision::dependency::DependencyData::new();
            data.add(own_node(&written, &staged, dependency).await, &[]);
            lore_revision::dependency::store_dependency_data(
                written.clone(),
                &staged,
                own_node(&written, &staged, file).await,
                lore_revision::dependency::DEPENDENCIES_KEY,
                &data,
            )
            .await
            .expect("record the dependency");
        }
        let token = written
            .try_write_token()
            .expect("a test repository carries a write token");
        let revision = staged
            .serialize(written.clone(), token)
            .await
            .expect("store the revision");

        let scopes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = scopes.clone();
        let hooked = lore_storage::test_util::HookedImmutableStore::wrap(
            immutable,
            move |call, _partition, _address| {
                if call == lore_storage::test_util::ImmutableCall::Get {
                    recorded
                        .lock()
                        .push(lore_io::pool::scope::current_priority());
                }
                Ok(())
            },
        );
        let tree = TempDir::new("lore-clone-walk-priority-tree-");
        let repository = Arc::new(
            RepositoryContext::new(
                default_repository_creation_args(hooked, mutable).with_path(tree.path()),
            )
            .with_write_token(
                lore_revision::repository::RepositoryWriteToken::acquire(tree.path()).await,
            ),
        );
        let state = State::deserialize(repository.clone(), revision)
            .await
            .expect("read the revision");
        scopes.lock().clear();
        (repository, tree, state, scopes, revision)
    }

    /// `entries` as owned names.
    fn names(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| entry.to_string()).collect()
    }

    /// The node at `path` in the tree of `state`.
    async fn own_node(
        repository: &Arc<RepositoryContext>,
        state: &State,
        path: &str,
    ) -> lore_revision::node::NodeID {
        state
            .locate_node(repository.clone(), path)
            .await
            .expect("locate the node")
            .into_own_node()
            .expect("the node is the tree's own")
    }

    /// Clones `state` into the working tree of `repository` with `options`.
    async fn clone_with(
        repository: Arc<RepositoryContext>,
        state: Arc<State>,
        options: CloneOptions,
    ) {
        let ctx = CloneContext {
            operation: repository
                .file_system()
                .begin_operation()
                .await
                .expect("Starting test operation"),
            repository,
            state,
            options: Arc::new(options),
            stats: Arc::default(),
            modified_times: Arc::default(),
        };
        clone_in_path(ctx).await.expect("cloning");
    }

    /// Cloning a revision read from the store loads every block of its walk inside a top-priority
    /// scope, so every get the walk makes runs at top priority.
    #[tokio::test]
    async fn the_walk_loads_its_blocks_at_top_priority() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (repository, tree, state, scopes, _) =
                    revision_recording_scopes(names(&["a", "d/", "d/b", "d/c"]), &[]).await;

                clone_with(repository, state, CloneOptions::default()).await;

                assert!(tree.path().join("d/c").exists());
                let scopes = scopes.lock();
                assert!(!scopes.is_empty(), "the walk loaded no block");
                assert!(
                    scopes.iter().all(|scope| *scope == Priority::Top),
                    "a get of the walk ran below top priority: {scopes:?}"
                );
            })
            .await;
    }

    /// Cloning a revision whose tree spans several node blocks loads every block the walkers
    /// reach inside a top-priority scope: those of the root's chain, which leaves its first block,
    /// those of a directory whose chain fills a block of its own, and those of the directories
    /// past them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_walkers_load_every_block_at_top_priority() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let wide = (0..BLOCK_NODE_COUNT).map(|index| format!("wide/w{index:04}"));
                let fillers = (0..BLOCK_NODE_COUNT).map(|index| format!("f{index:04}"));
                let entries = names(&["wide/"])
                    .into_iter()
                    .chain(wide)
                    .chain(fillers)
                    .chain(names(&["late/", "late/inner/", "late/inner/x"]));
                let (repository, tree, state, scopes, _) =
                    revision_recording_scopes(entries, &[]).await;

                clone_with(repository, state.clone(), CloneOptions::default()).await;

                assert!(state.block_count() > 2, "{} blocks", state.block_count());

                assert!(tree.path().join("late/inner/x").exists());
                assert!(tree.path().join("wide/w0511").exists());
                let scopes = scopes.lock();
                assert!(!scopes.is_empty(), "the walk loaded no block");
                assert!(
                    scopes.iter().all(|scope| *scope == Priority::Top),
                    "a get of the walk ran below top priority: {scopes:?}"
                );
            })
            .await;
    }

    /// Loading a linked tree for the walkers, its revision's state and the root its link mounts,
    /// runs every get at top priority, though the caller runs outside every scope.
    #[tokio::test]
    async fn a_linked_tree_loads_at_top_priority() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (repository, _tree, _state, scopes, revision) =
                    revision_recording_scopes(names(&["a", "d/", "d/b"]), &[]).await;
                let (state, root) = lore_revision::repository::clone::walkers::load_linked_tree(
                    repository, revision, ROOT_NODE,
                )
                .await
                .expect("load the linked tree");

                assert!(root.child().is_some(), "the root holds the tree");
                assert!(state.block_count() > 0);
                let scopes = scopes.lock();
                assert!(!scopes.is_empty(), "the load made no get");
                assert!(
                    scopes.iter().all(|scope| *scope == Priority::Top),
                    "a get of the load ran below top priority: {scopes:?}"
                );
            })
            .await;
    }

    /// Cloning a root file and the files it depends on loads every block, name table and file
    /// metadata the dependency walk reads at top priority: the walk's block loads, the
    /// dependency data of each file it follows, and the path of each dependency, whose directory
    /// is in another node block than the root file's.
    #[tokio::test]
    async fn the_dependency_walk_loads_at_top_priority() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let fillers = (0..BLOCK_NODE_COUNT).map(|index| format!("f{index:04}"));
                let entries = names(&["root.txt"])
                    .into_iter()
                    .chain(fillers)
                    .chain(names(&["deps/", "deps/dep.txt"]));
                let (repository, tree, state, scopes, _) =
                    revision_recording_scopes(entries, &[("root.txt", "deps/dep.txt")]).await;

                clone_with(
                    repository,
                    state,
                    CloneOptions {
                        root_files: vec!["root.txt".to_string()],
                        ..Default::default()
                    },
                )
                .await;

                assert!(tree.path().join("deps/dep.txt").exists(), "the dependency");
                assert!(!tree.path().join("f0000").exists(), "no other file");
                let scopes = scopes.lock();
                assert!(!scopes.is_empty(), "the walk loaded nothing");
                assert!(
                    scopes.iter().all(|scope| *scope == Priority::Top),
                    "a get of the dependency walk ran below top priority: {scopes:?}"
                );
            })
            .await;
    }

    /// A tree warm-up, which runs in the background, loads its blocks at the default priorities,
    /// never at top.
    #[tokio::test]
    async fn a_tree_warm_up_loads_at_the_default_priorities() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (repository, _tree, state, scopes, _) =
                    revision_recording_scopes(names(&["a", "d/", "d/b", "e/", "e/f"]), &[]).await;

                let warmed = warm_tree(repository, state, u32::MAX, never())
                    .await
                    .expect("warm the tree");

                assert!(warmed.blocks > 0, "the warm-up loaded no block");
                let scopes = scopes.lock();
                assert!(!scopes.is_empty(), "the warm-up loaded nothing");
                assert!(
                    !scopes.contains(&Priority::Top),
                    "a get of the warm-up ran at top priority: {scopes:?}"
                );
            })
            .await;
    }
}

/// A refused URL leaves the instance `--force` would replace in place.
#[tokio::test]
async fn a_forced_clone_of_a_url_with_a_question_mark_keeps_the_existing_instance() {
    let dir = TempDir::new("a-forced-clone-of-a-url-with-a-question-mark-");
    let dot_lore = dir.child(lore_revision::repository::DOT_LORE);
    std::fs::create_dir(&dot_lore).expect("making the Lore directory");
    let execution = test_execution_with(LoreGlobalArgs {
        force: 1,
        ..Default::default()
    });

    let result = LORE_CONTEXT
        .scope(
            execution,
            Box::pin(clone(
                "lores://host/org/qname?draft",
                "",
                dir.path(),
                None,
                None,
                None,
                CloneOptions::default(),
            )),
        )
        .await;

    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.is_invalid_arguments()),
        "{result:?}"
    );
    assert!(dot_lore.exists(), "the refused clone removed the instance");
}

/// A refused URL leaves the instance `--force` would replace in place.
#[tokio::test]
async fn a_forced_clone_of_a_url_with_a_dot_segment_keeps_the_existing_instance() {
    let dir = TempDir::new("a-forced-clone-of-a-url-with-a-dot-segment-");
    let dot_lore = dir.child(lore_revision::repository::DOT_LORE);
    std::fs::create_dir(&dot_lore).expect("making the Lore directory");
    let execution = test_execution_with(LoreGlobalArgs {
        force: 1,
        ..Default::default()
    });

    let result = LORE_CONTEXT
        .scope(
            execution,
            Box::pin(clone(
                "lores://host/other/../org/name",
                "",
                dir.path(),
                None,
                None,
                None,
                CloneOptions::default(),
            )),
        )
        .await;

    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.is_invalid_arguments()),
        "{result:?}"
    );
    assert!(dot_lore.exists(), "the refused clone removed the instance");
}
