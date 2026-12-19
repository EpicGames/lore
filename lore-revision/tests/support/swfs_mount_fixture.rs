// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A mount the mount manager made, serving a revision a test describes, for the tests of what SWFS
//! asks the mount to read and of what the application then reads through it.
//!
//! Mounting needs the `EpicVFS` driver running, and hangs without it, so a machine without the
//! driver sets `LORE_TEST_NO_SWFS`, which skips the test, as `-m "not swfs"` does the smoke
//! tests. The mount manager, through which SWFS's callbacks find their mount, is made once in a
//! process, so each test that mounts through this fixture runs in a process of its own.
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::CString;
use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::FutureExt;
use lore_base::env::CallEnvironment;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::mount_manager::MountRecord;
use lore_revision::fs::mount_manager_state::MountManagerState;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::fs::swfs::callback_counters::CallbackCounters;
use lore_revision::fs::swfs::file::SwfsFile;
use lore_revision::fs::swfs::file::SwfsFileArray;
use lore_revision::fs::swfs::mount_resources::SwfsExecutionToken;
use lore_revision::fs::swfs::paths::MountPath;
use lore_revision::fs::swfs::served_tree::ServedTree;
use lore_revision::global::SwfsSettings;
use lore_revision::global::external_dir::canonical_global;
use lore_revision::global::external_dir::create_external_dir;
use lore_revision::global::external_dir::resolve::resolve;
use lore_revision::instance::InstanceId;
use lore_revision::interface::ExecutionContext;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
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

/// How long SWFS is given to ask for a batch after the read that sets it off returns. It asks on
/// a thread of its own, within milliseconds.
const BATCH_WAIT: Duration = Duration::from_secs(30);

/// A file of the revision a mount serves.
pub struct RevisionFile {
    /// Its path from the root, with `/` between the names. The directories above it are made.
    pub path: String,
    pub content: Vec<u8>,
    /// Whether the repository's store holds the content. The repository has no remote, so a read
    /// of content its store lacks fails.
    pub stored: bool,
}

/// A mount serving the revision a test described.
pub struct Served {
    mount: Arc<SwfsInterface>,
    pub mount_path: PathBuf,
    pub repository: Arc<RepositoryContext>,
}

impl Served {
    /// The mount's counts of what SWFS asked it for.
    pub fn callbacks(&self) -> &CallbackCounters {
        self.mount.resources().callbacks()
    }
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

fn address_of(content: &[u8]) -> Address {
    Address {
        hash: lore_storage::hash::hash_slice(content),
        context: Context::from([4; 16]),
    }
}

/// Puts `content` in the immutable store of `repository`, at the address the node of a
/// [`RevisionFile`] holding it names.
pub async fn store(repository: &Arc<RepositoryContext>, content: &[u8]) {
    repository
        .immutable_store()
        .put(
            repository.id,
            address_of(content),
            Fragment {
                flags: FragmentFlags::PayloadStoredLocal.bits(),
                size_payload: content.len() as u32,
                size_content: content.len() as u64,
            },
            Some(Bytes::copy_from_slice(content)),
            false,
        )
        .await
        .expect("storing a file's content");
}

/// A revision of `repository` holding `files`, with the content of those marked stored in its
/// immutable store.
async fn revision_holding(
    repository: &Arc<RepositoryContext>,
    files: &[RevisionFile],
) -> Arc<State> {
    let state = State::new();
    let mut directories: HashMap<String, NodeID> = HashMap::new();
    for file in files {
        let mut names = file.path.split('/').peekable();
        let mut parent = ROOT_NODE;
        let mut above = String::new();
        while let Some(name) = names.next() {
            let name_hash = lore_storage::hash::hash_string(name);
            if names.peek().is_none() {
                if file.stored {
                    store(repository, &file.content).await;
                }
                let node = Node {
                    flags: NodeFlags::File.bits(),
                    name_hash,
                    address: address_of(&file.content),
                    size: file.content.len() as u64,
                    ..Default::default()
                };
                state
                    .node_add(repository.clone(), parent, node, name)
                    .await
                    .expect("adding a file");
                break;
            }
            above.push('/');
            above.push_str(name);
            parent = if let Some(directory) = directories.get(&above) {
                *directory
            } else {
                let node = Node {
                    name_hash,
                    ..Default::default()
                };
                let directory = state
                    .node_add(repository.clone(), parent, node, name)
                    .await
                    .expect("adding a directory");
                directories.insert(above.clone(), directory);
                directory
            };
        }
    }
    state
}

/// Has the mount at `mount_path` serve a revision holding `files`, and SWFS learn of it.
async fn serve(mount_path: &Path, files: &[RevisionFile]) -> Served {
    let manager = MountManagerState::mount_manager().expect("the mount manager");
    let mount = manager
        .swfs()
        .interface_at(&MountPath::new(mount_path).expect("mount path"))
        .expect("the mount");
    let repository = mount.resources().repository();
    let revision = revision_holding(&repository, files).await;
    mount.resources().serve_for_test(ServedTree::new(
        repository.clone(),
        Some(revision),
        Vec::new(),
    ));
    // SWFS takes a new mount to hold nothing and asks for no listing of its root: it learns what
    // the revision holds there from a thaw that names the root, as a clone's does. This thaw is
    // one kept as unfinished, which the mount applies as it is, where an operation's would load
    // the instance's revision, which the test has none of.
    let operation = mount.lock_operation().await.expect("hold the mount");
    let operation = mount
        .freeze(SwfsExecutionToken::new(), operation)
        .await
        .expect("freeze");
    drop(operation);
    let root = SwfsFile::new(
        CString::new(r"\").expect("a path"),
        &FileInfo::Directory,
        None,
    )
    .expect("the root's entry");
    mount.keep_failed_thaw(SwfsFileArray::new(vec![root]));
    mount
        .wait_for_ready()
        .await
        .expect("the thaw naming the root");
    assert!(!mount.has_failed_thaw(), "the thaw is finished");
    Served {
        mount,
        mount_path: mount_path.to_path_buf(),
        repository,
    }
}

/// Runs `test` over a mount serving a revision that holds `files`, in a global data directory of
/// its own, and closes the mount whatever `test` shows: the driver doesn't tear down the mount of
/// a process that ended without closing it. `name` names the test's temporary directories.
///
/// Returns without running `test` where `LORE_TEST_NO_SWFS` is set.
pub async fn with_mount_serving(
    name: &str,
    files: Vec<RevisionFile>,
    test: impl AsyncFnOnce(&Served),
) {
    if std::env::var_os("LORE_TEST_NO_SWFS").is_some() {
        eprintln!("skipped: LORE_TEST_NO_SWFS is set");
        return;
    }
    let global = TempDir::new(&format!("lore-swfs-{name}-global-"));
    let parent = TempDir::new(&format!("lore-swfs-{name}-mount-"));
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
            MountManagerState::initialize(Some(SwfsSettings::default()))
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
            let outcome = AssertUnwindSafe(async {
                let served = serve(&mount_path, &files).await;
                test(&served).await;
            })
            .catch_unwind()
            .await;
            manager.swfs().close_all().await.expect("closing the mount");
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        })
        .await;
}

/// Opens the file at `path` through the mount, panicking if the open fails, and answers what
/// reading all of it gives. Runs on a blocking thread: a read of the mount blocks its thread
/// until the mount has answered SWFS.
///
/// Opened apart from the read, where `std::fs::read` does both, so that a failure is the read's.
// On tokio's blocking pool, as the read waits on the mount: it would hold a thread of the small
// pool `lore_spawn_blocking!` runs on, which the mount's own blocking work uses.
#[allow(clippy::verbose_file_reads, clippy::disallowed_methods)]
pub async fn read_through_mount(path: PathBuf) -> std::io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path).expect("opening through the mount");
        let mut content = Vec::new();
        file.read_to_end(&mut content).map(|_| content)
    })
    .await
    .expect("the read")
}

/// Reads the file at `path` in a directory of `files` files, the first read in that directory, and
/// waits for SWFS to have asked the mount for a batch of reads and for as many reads as the
/// directory has files. Answers what the read gave.
///
/// The counts are the mount's, so a caller keeps other reads of the mount from running meanwhile.
pub async fn first_read_setting_off_a_batch(
    served: &Served,
    path: PathBuf,
    files: usize,
) -> Vec<u8> {
    let callbacks = served.callbacks();
    let before = callbacks.mark();
    let batches_before = callbacks.read_batches();
    let read = read_through_mount(path).await.expect("the read");
    let asked_by = Instant::now() + BATCH_WAIT;
    while callbacks.read_batches() == batches_before
        || callbacks.since(before).read_file < files as u64
    {
        assert!(
            Instant::now() < asked_by,
            "SWFS asked for {} batches of reads and {} reads after the first read in a \
             directory of {files} files",
            callbacks.read_batches() - batches_before,
            callbacks.since(before).read_file
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    read
}
