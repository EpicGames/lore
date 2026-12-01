// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! SWFS fetches a directory's small files ahead of their first read, and asks the mount for them
//! as a batch of reads (`read_files`): that it asks, given how the mount sets SWFS up, and that
//! each file then holds its own content.
//!
//! Mounting needs the `EpicVFS` driver running, and hangs without it, so a machine without the
//! driver sets `LORE_TEST_NO_SWFS`, which skips the test, as `-m "not swfs"` does the smoke
//! tests. The test runs on Windows x86-64 only.
#![cfg(all(windows, target_arch = "x86_64"))]
#![allow(clippy::disallowed_methods)]

use std::ffi::CString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use lore_base::env::CallEnvironment;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::mount_manager::MountRecord;
use lore_revision::fs::mount_manager_state::MountManagerState;
use lore_revision::fs::swfs::file::SwfsFile;
use lore_revision::fs::swfs::file::SwfsFileArray;
use lore_revision::fs::swfs::mount_resources::SwfsExecutionToken;
use lore_revision::fs::swfs::paths::MountPath;
use lore_revision::fs::swfs::served_tree::ServedTree;
use lore_revision::global::external_dir::canonical_global;
use lore_revision::global::external_dir::create_external_dir;
use lore_revision::global::external_dir::resolve::resolve;
use lore_revision::instance::InstanceId;
use lore_revision::interface::ExecutionContext;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryConfig;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::VfsConfig;
use lore_revision::repository::VfsType;
use lore_revision::state::State;
use lore_storage::Address;
use lore_storage::Context;
use lore_storage::Fragment;
use lore_storage::fragment_flags::FragmentFlags;

/// How long SWFS is given to ask for the batch after the read that sets it off returns. It asks
/// on a thread of its own, within milliseconds.
const BATCH_WAIT: Duration = Duration::from_secs(30);

/// The create and write time the directory is described to SWFS with, a Windows file time in
/// 2026.
const DIRECTORY_TIME: u64 = 134_100_000_000_000_000;

/// The files of the one directory the revision holds: enough that SWFS fetches them ahead.
const FILES: usize = 24;

fn file_name(index: usize) -> String {
    format!("file{index:02}.txt")
}

fn file_content(index: usize) -> Vec<u8> {
    format!("contents of file {index}").into_bytes()
}

/// A call whose global data directory is `global`, so the test does not touch the real one.
fn execution_in(global: &Path) -> Arc<ExecutionContext> {
    let environment = CallEnvironment {
        values: [Some(global.display().to_string()), None, None],
    };
    Arc::new(
        ExecutionContext::new_client_with_user_id(
            Default::default(),
            EventDispatcher::no_dispatch(),
            "test-user".to_string(),
        )
        .with_environment(environment),
    )
}

/// A revision of `repository` holding [`FILES`] files in the directory `dir`, with their content
/// in its immutable store.
async fn revision_of_one_directory(repository: &Arc<RepositoryContext>) -> Arc<State> {
    let state = State::new();
    let directory = state
        .node_add(
            repository.clone(),
            ROOT_NODE,
            Node {
                name_hash: lore_storage::hash::hash_string("dir"),
                ..Default::default()
            },
            "dir",
        )
        .await
        .expect("adding the directory");
    for index in 0..FILES {
        let content = file_content(index);
        let address = Address {
            hash: lore_storage::hash::hash_slice(&content),
            context: Context::from([4; 16]),
        };
        repository
            .immutable_store()
            .put(
                repository.id,
                address,
                Fragment {
                    flags: FragmentFlags::PayloadStoredLocal.bits(),
                    size_payload: content.len() as u32,
                    size_content: content.len() as u64,
                },
                Some(Bytes::from(content.clone())),
                false,
            )
            .await
            .expect("storing a file's content");
        let name = file_name(index);
        state
            .node_add(
                repository.clone(),
                directory,
                Node {
                    flags: NodeFlags::File.bits(),
                    name_hash: lore_storage::hash::hash_string(&name),
                    address,
                    size: content.len() as u64,
                    ..Default::default()
                },
                &name,
            )
            .await
            .expect("adding a file");
    }
    state
}

/// Reads the file at `path` through the mount, off the runtime's threads, which a read of the
/// mount blocks until the mount has answered SWFS.
async fn read_through_mount(path: PathBuf) -> Vec<u8> {
    tokio::task::spawn_blocking(move || std::fs::read(&path).expect("reading through the mount"))
        .await
        .expect("the read")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_read_in_a_directory_has_swfs_ask_for_its_other_files_as_a_batch() {
    if std::env::var_os("LORE_TEST_NO_SWFS").is_some() {
        eprintln!("skipped: LORE_TEST_NO_SWFS is set");
        return;
    }
    let global = TempDir::new("lore-swfs-read-batches-global-");
    let parent = TempDir::new("lore-swfs-read-batches-mount-");
    let mount_path = parent.path().join("mount");
    let config = RepositoryConfig {
        vfs: Some(VfsConfig {
            vfs_type: VfsType::Swfs,
            ..Default::default()
        }),
        ..Default::default()
    };

    LORE_CONTEXT
        .scope(execution_in(global.path()), async {
            // Mounted by the mount manager, as a service mounts an instance: SWFS's callbacks
            // find their mount through it.
            MountManagerState::initialize()
                .await
                .expect("the mount manager");
            let manager = MountManagerState::mount_manager().expect("the mount manager");
            let instance_id = InstanceId::generate();
            let external = resolve().expect("resolve the external root");
            let record = Arc::new(MountRecord {
                external_dir: create_external_dir(&external, instance_id)
                    .expect("create the external directory"),
                global: canonical_global(&external.global).expect("the global data directory"),
            });
            manager
                .swfs()
                .create_mount(
                    &mount_path,
                    &config,
                    RepositoryId::default(),
                    (instance_id, record),
                )
                .await
                .expect("mount");
            let mount = manager
                .swfs()
                .interface_at(&MountPath::new(&mount_path).expect("mount path"))
                .expect("the mount");
            let repository = mount.resources().repository();
            let revision = revision_of_one_directory(&repository).await;
            mount.resources().serve_for_test(ServedTree::new(
                repository,
                Some(revision),
                Vec::new(),
            ));
            // SWFS takes a new mount to hold nothing and asks for no listing of its root: it
            // learns what the revision holds there from a thaw that names the root, as a clone's
            // does. This thaw is one kept as unfinished, which the mount applies as it is, where
            // an operation's would load the instance's revision, which the test has none of.
            let operation = mount.lock_operation().await.expect("hold the mount");
            let operation = mount
                .freeze(SwfsExecutionToken::new(), operation)
                .await
                .expect("freeze");
            drop(operation);
            let mut root = SwfsFile::new(
                CString::new(r"\").expect("a path"),
                &FileInfo::Directory,
                None,
            )
            .expect("the root's entry");
            root.set_times(DIRECTORY_TIME);
            mount.keep_failed_thaw(SwfsFileArray::new(vec![root]));
            mount
                .wait_for_ready()
                .await
                .expect("the thaw naming the root");
            assert!(!mount.has_failed_thaw(), "the thaw is finished");
            let callbacks = mount.resources().callbacks();
            let before = callbacks.mark();
            assert_eq!(callbacks.read_batches(), 0);
            let directory = mount_path.join("dir");

            let first = read_through_mount(directory.join(file_name(0))).await;

            assert_eq!(first, file_content(0));
            // The batch asks for every other file of the directory: each of its reads counts
            // as a read, and nothing else has read them.
            let asked_by = Instant::now() + BATCH_WAIT;
            while callbacks.read_batches() == 0
                || callbacks.since(before).read_file < FILES as u64
            {
                assert!(
                    Instant::now() < asked_by,
                    "SWFS asked for {} batches of reads and {} reads after the first read in a                      directory of {FILES} files",
                    callbacks.read_batches(),
                    callbacks.since(before).read_file
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            for index in 0..FILES {
                assert_eq!(
                    read_through_mount(directory.join(file_name(index))).await,
                    file_content(index),
                    "{} read as another file's content",
                    file_name(index)
                );
            }
            manager.swfs().close_all().await.expect("closing the mount");
        })
        .await;
}
