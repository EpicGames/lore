// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A stage, a marking of files dirty, an unstage and a status with scan of an instance that mounts
//! a layer, and a stage inside a link's mount, each stopped at each of its checks in turn, and what
//! each stop leaves of the staged changes.
//!
//! Each run starts from an instance made afresh, as a call run to its end changes it. A call
//! stopped where it takes a cancel reports `Cancelled` and leaves the staged changes of the
//! instance and of the layer as they were, but for a marking of files dirty, which stores the
//! layer's marks before the instance's, and an unstage, which stores the instance's staged changes
//! before the layer's, each of which can stop between the two. A call stopped where it takes no
//! cancel goes on and leaves what it leaves run to its end.

#![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

use std::collections::BTreeSet;
use std::panic::Location;
use std::path::Path;
use std::sync::Arc;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::file::unstage::UnstageOptions;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::layer;
use lore_revision::layer::Layer;
use lore_revision::lore::RepositoryId;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::status::StatusOptions;
use lore_revision::runtime::Cancellation;
use lore_revision::stage::StageOptions;
use serde::Serialize;

use crate::helper::*;

/// Where the instance mounts the layer, the layer's file and the instance's own file, each as the
/// instance's working tree holds it.
const MOUNT: &str = "mount";
const LAYER_FILE: &str = "mount/kept.txt";
/// The layer's file as the layer's repository holds it.
const LAYER_SOURCE_FILE: &str = "kept.txt";
const OWN_FILE: &str = "own.txt";

/// An instance mounting the whole of a second repository at [`MOUNT`], each with a revision of
/// its own, whose working tree holds the layer's files and an edit of its own file and of the
/// layer's file.
struct Layered {
    instance: TestRepository,
    _source: TestRepository,
}

/// Writes `layers` as the layer set of the instance `repository` names.
///
/// Written rather than added through [`layer::add`], which resolves the layer repository through
/// the instance's remote and this fixture has none.
async fn save_layers(repository: &Arc<RepositoryContext>, layers: Vec<Layer>) {
    #[derive(Serialize)]
    struct LayerConfig {
        layers: Vec<Layer>,
    }

    lore_revision::util::config::save(
        &LayerConfig { layers },
        layer::layer_config_path(repository).expect("Layer config path"),
    )
    .await
    .expect("Failed to write the layer set");
}

async fn layered() -> Layered {
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");
    let source = test_repository_create_over_stores(
        immutable_store.clone(),
        mutable_store.clone(),
        RepositoryId::from(uuid::Uuid::now_v7()),
    )
    .await;
    std::fs::create_dir_all(source.path.join("dir")).expect("Create directory failed");
    test_file_write(
        source.path.join(LAYER_SOURCE_FILE).as_path(),
        b"drawn by the layer",
    );
    test_file_write(source.path.join("dir/inner.txt").as_path(), b"inner");
    let layer_revision = test_commit_tree(&source, "Layer content").await.revision();

    let instance = test_repository_create_over_stores(
        immutable_store,
        mutable_store,
        RepositoryId::from(uuid::Uuid::now_v7()),
    )
    .await;
    test_file_write(
        instance.path.join(OWN_FILE).as_path(),
        b"held by the instance",
    );
    test_commit_tree(&instance, "First").await;
    crate::dirty_move_fixture::record_branch_metadata(&instance).await;
    save_layers(
        &instance.repository,
        vec![Layer {
            target_path: MOUNT.to_string(),
            source_path: String::new(),
            repository: source.repository.id,
            metadata: None,
            current: layer_revision,
            staged: Hash::default(),
        }],
    )
    .await;
    let mount = instance.path.join(MOUNT);
    std::fs::create_dir_all(mount.join("dir")).expect("Create directory failed");
    test_file_write(mount.join("dir/inner.txt").as_path(), b"inner");
    test_file_write(
        instance.path.join(LAYER_FILE).as_path(),
        b"edited in the mount",
    );
    test_file_write(
        instance.path.join(OWN_FILE).as_path(),
        b"edited by the instance",
    );
    Layered {
        instance,
        _source: source,
    }
}

/// Whether the instance holds staged changes, and whether its layer does.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LayeredLeaves {
    instance_staged: bool,
    layer_staged: bool,
}

async fn layered_leaves(layered: &Layered) -> LayeredLeaves {
    let repository = &layered.instance.repository;
    let staged = lore_revision::instance::load_staged_revision(repository)
        .await
        .expect("Failed to load the staged anchor");
    let layer = layer::list(repository.clone())
        .await
        .expect("Failed to read the layer set")
        .pop()
        .expect("The fixture mounts one layer");
    LayeredLeaves {
        instance_staged: staged.is_some_and(|staged| !staged.is_zero()),
        layer_staged: layer.staged_revision().is_some(),
    }
}

const NOTHING_STAGED: LayeredLeaves = LayeredLeaves {
    instance_staged: false,
    layer_staged: false,
};
const BOTH_STAGED: LayeredLeaves = LayeredLeaves {
    instance_staged: true,
    layer_staged: true,
};
const LAYER_STAGED: LayeredLeaves = LayeredLeaves {
    instance_staged: false,
    layer_staged: true,
};

/// `names`, paths of the working tree at `root`, as a call takes them.
fn paths_below(root: &Path, names: &[&str]) -> LoreArray<LoreString> {
    LoreArray::from_vec(
        names
            .iter()
            .map(|name| LoreString::from(&root.join(name)))
            .collect(),
    )
}

/// Runs `call` on an instance `fixture` makes afresh, as a call `cancellation` cancels, and answers
/// what it reported, `Err(true)` for `Cancelled`, and what `leaves` reads of what it left.
async fn run_stopped<T, R>(
    fixture: &impl AsyncFn() -> T,
    call: &impl AsyncFn(&T) -> Result<(), bool>,
    leaves: &impl AsyncFn(&T) -> R,
    cancellation: Cancellation,
) -> (Result<(), bool>, R) {
    let made = fixture().await;
    let reported = LORE_CONTEXT
        .scope(cancellable_test_execution(cancellation), call(&made))
        .await;
    (reported, leaves(&made).await)
}

/// A stop of [`stop_at_each_check`]: the check it stopped the call at, whether the call went on,
/// and what the call left.
#[derive(Debug)]
pub(crate) struct CheckStop<R> {
    pub(crate) site: &'static Location<'static>,
    pub(crate) went_on: bool,
    pub(crate) left: R,
}

/// Stops `call`, run on an instance `fixture` makes afresh each time, at each of its checks in turn,
/// and asserts that a stop that reports `Cancelled` leaves one of `stopped`, and a stop that goes
/// on leaves `done`, which the call run to its end leaves. Answers each stop, in the order of the
/// checks.
pub(crate) async fn stop_at_each_check<T, R: PartialEq + std::fmt::Debug>(
    fixture: impl AsyncFn() -> T,
    call: impl AsyncFn(&T) -> Result<(), bool>,
    leaves: impl AsyncFn(&T) -> R,
    stopped: &[R],
    done: R,
) -> Vec<CheckStop<R>> {
    let counted = Cancellation::new();
    let counting = test_util::start_sweep(&counted, 0);
    let (reported, left) = run_stopped(&fixture, &call, &leaves, counted).await;
    test_util::end_sweep(&counting);
    assert_eq!(reported, Ok(()), "The call succeeds");
    assert_eq!(left, done, "What the call leaves run to its end");
    let count = counting.sites().len();
    assert!(count > 0, "The call checks");

    let mut stops = Vec::with_capacity(count);
    for stop_at in 1..=count {
        let call_cancellation = Cancellation::new();
        let stopping = test_util::start_sweep(&call_cancellation, stop_at);
        let (reported, left) = run_stopped(&fixture, &call, &leaves, call_cancellation).await;
        test_util::end_sweep(&stopping);
        let site = stopping.stopped_at().expect("The sweep stops the call");
        match reported {
            Ok(()) => assert_eq!(left, done, "Stopped at {site} where it takes no cancel"),
            Err(true) => assert!(
                stopped.contains(&left),
                "Stopped at {site}, the call leaves {left:?}"
            ),
            Err(false) => panic!("Stopped at {site}, the call fails otherwise"),
        }
        stops.push(CheckStop {
            site,
            went_on: reported.is_ok(),
            left,
        });
    }
    stops
}

#[tokio::test]
async fn a_stage_of_paths_in_a_layer_and_beside_it_stops_storing_nothing() {
    in_execution(async {
        stop_at_each_check(
            layered,
            async |layered: &Layered| {
                let instance = &layered.instance;
                lore_revision::file::stage::stage(
                    instance.repository.clone(),
                    &instance.write_token,
                    paths_below(&instance.path, &[OWN_FILE, LAYER_FILE]),
                    StageOptions::default(),
                )
                .await
                .map(drop)
                .map_err(|err| err.is_cancelled())
            },
            layered_leaves,
            &[NOTHING_STAGED],
            BOTH_STAGED,
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn a_stage_of_the_tree_with_scan_stops_storing_nothing_in_the_instance_or_its_layer() {
    in_execution(async {
        stop_at_each_check(
            layered,
            async |layered: &Layered| {
                let instance = &layered.instance;
                lore_revision::file::stage::stage(
                    instance.repository.clone(),
                    &instance.write_token,
                    paths_below(&instance.path, &[""]),
                    StageOptions {
                        scan: true,
                        ..Default::default()
                    },
                )
                .await
                .map(drop)
                .map_err(|err| err.is_cancelled())
            },
            layered_leaves,
            &[NOTHING_STAGED],
            BOTH_STAGED,
        )
        .await;
    })
    .await;
}

/// The layer's marks are stored before the instance's, so a stop between the two leaves the
/// layer's alone.
#[tokio::test]
async fn a_marking_of_files_dirty_in_a_layer_and_beside_it_stops_with_each_tree_whole() {
    in_execution(async {
        stop_at_each_check(
            layered,
            async |layered: &Layered| {
                let instance = &layered.instance;
                lore_revision::file::dirty::dirty(
                    instance.repository.clone(),
                    paths_below(&instance.path, &[OWN_FILE, LAYER_FILE]),
                )
                .await
                .map(drop)
                .map_err(|err| err.is_cancelled())
            },
            layered_leaves,
            &[NOTHING_STAGED, LAYER_STAGED],
            BOTH_STAGED,
        )
        .await;
    })
    .await;
}

/// Whether the instance's edit of [`OWN_FILE`] is staged, and whether the layer's edit of
/// [`LAYER_FILE`] is. An unstage of an edit leaves it marked dirty, so the staged anchor and the
/// layer's staged pin stay.
async fn layered_edits_staged(layered: &Layered) -> LayeredLeaves {
    let repository = &layered.instance.repository;
    let layer = layer::list(repository.clone())
        .await
        .expect("Failed to read the layer set")
        .pop()
        .expect("The fixture mounts one layer");
    let layer_state = layer
        .deserialize_current_and_staged(repository.clone())
        .await
        .expect("Failed to read the layer's states");
    let layer_edit = layer_state
        .state_staged
        .find_node(layer_state.repository.clone(), LAYER_SOURCE_FILE)
        .await
        .expect("The layer holds its file");
    LayeredLeaves {
        instance_staged: next_node(repository, OWN_FILE).await.is_staged(),
        layer_staged: layer_edit.is_staged(),
    }
}

/// The instance of [`layered`] with its edit and the layer's staged.
async fn layered_and_staged() -> Layered {
    let layered = layered().await;
    let instance = &layered.instance;
    lore_revision::file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        paths_below(&instance.path, &[OWN_FILE, LAYER_FILE]),
        StageOptions::default(),
    )
    .await
    .expect("Failed to stage the edits");
    layered
}

/// An unstage of an edit of the instance and one of its layer, stopped in the instance's walk,
/// leaves both edits staged. It stores the instance's staged changes before the layer's, so a stop
/// before the layer, before the layer's path or before the layer's store leaves the instance's edit
/// unstaged and the layer's staged.
#[tokio::test]
async fn an_unstage_of_paths_in_a_layer_and_beside_it_stops_with_each_tree_whole() {
    in_execution(async {
        let stops = stop_at_each_check(
            layered_and_staged,
            async |layered: &Layered| {
                let instance = &layered.instance;
                lore_revision::file::unstage::unstage(
                    instance.repository.clone(),
                    &instance.write_token,
                    paths_below(&instance.path, &[OWN_FILE, LAYER_FILE]),
                    UnstageOptions::default(),
                )
                .await
                .map_err(|err| err.is_cancelled())
            },
            layered_edits_staged,
            &[BOTH_STAGED, LAYER_STAGED],
            NOTHING_STAGED,
        )
        .await;
        let at_the_layer: BTreeSet<_> = stops
            .iter()
            .filter(|stop| {
                !stop.went_on
                    && stop.left == LAYER_STAGED
                    && stop
                        .site
                        .file()
                        .replace('\\', "/")
                        .ends_with("src/file/unstage.rs")
            })
            .map(|stop| stop.site)
            .collect();
        assert_eq!(
            at_the_layer.len(),
            3,
            "The unstage stops at the layer, before its path and before its store: {stops:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_status_with_scan_of_an_instance_with_a_layer_stops_storing_nothing() {
    in_execution(async {
        stop_at_each_check(
            layered,
            async |layered: &Layered| {
                lore_revision::repository::status::status_boxed(
                    layered.instance.repository.clone(),
                    None,
                    StatusOptions {
                        staged: true,
                        scan: true,
                        check_dirty: false,
                        reset: false,
                        sync_point: false,
                        revision_only: false,
                        count: false,
                    },
                )
                .await
                .map_err(|err| err.is_cancelled())
            },
            layered_leaves,
            &[NOTHING_STAGED],
            BOTH_STAGED,
        )
        .await;
    })
    .await;
}

/// An instance whose staged tree holds a link at `Mnt`, registered and not staged, pinning a
/// revision that holds the folder `x`, and whose working tree holds a new file in that folder,
/// with the staged revision the instance holds.
async fn linked() -> (Arc<RepositoryContext>, TempDir, Option<Hash>) {
    let (repository, tempdir) = committed_repository("", &["README.txt".to_string()]).await;
    let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
    let (pin, _) = linked_tree(&repository, linked_id, &[("x", in_memory::directory("x"))]).await;
    mount_at(&repository, "Mnt", linked_id, pin, ROOT_NODE, false).await;
    std::fs::create_dir_all(tempdir.path().join("Mnt/x"))
        .expect("Failed to create the mount's folder");
    test_file_write(
        tempdir.path().join("Mnt/x/new.txt").as_path(),
        b"added in the link",
    );
    let staged = staged_revision(&repository).await;
    (repository, tempdir, staged)
}

/// The staged revision of the instance `repository` names.
async fn staged_revision(repository: &Arc<RepositoryContext>) -> Option<Hash> {
    lore_revision::instance::load_staged_revision(repository)
        .await
        .expect("Failed to load the staged anchor")
}

/// A stage of a file added in a link's mount stops leaving the staged revision as it was, or,
/// stopped where it takes no cancel, stores the link's new staged pin.
#[tokio::test]
async fn a_stage_in_a_link_mount_stops_leaving_the_staged_revision_as_it_was() {
    in_execution(async {
        stop_at_each_check(
            linked,
            async |(repository, tempdir, _): &(Arc<RepositoryContext>, TempDir, Option<Hash>)| {
                let token = repository
                    .try_write_token()
                    .expect("The repository was opened for writing");
                lore_revision::file::stage::stage(
                    repository.clone(),
                    token,
                    paths_below(tempdir.path(), &["Mnt/x/new.txt"]),
                    StageOptions::default(),
                )
                .await
                .map(drop)
                .map_err(|err| err.is_cancelled())
            },
            async |(repository, _, before): &(Arc<RepositoryContext>, TempDir, Option<Hash>)| {
                staged_revision(repository).await != *before
            },
            &[false],
            true,
        )
        .await;
    })
    .await;
}
