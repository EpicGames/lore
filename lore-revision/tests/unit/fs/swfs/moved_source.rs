// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A file the user moved that SWFS still reads at the path it had: where SWFS says that path is,
//! what a read of it is answered with, and what a thaw names for it.
// A fixture writes a file the mount holds directly, as a user would.
#![allow(clippy::disallowed_methods)]

use std::ffi::CStr;
use std::ffi::CString;

use dashmap::DashSet;
use lore_base::test_util::TempDir;
use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSFile;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSReadFlag_MovedSource;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSReadRequest;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSThawFlag_SourceOnly;
use lore_revision::fs::swfs::file::SwfsFile;
use lore_revision::fs::swfs::frozen_files::FrozenFile;
use lore_revision::fs::swfs::frozen_files::FrozenListCollector;
use lore_revision::fs::swfs::frozen_files::source_paths_in;
use lore_revision::fs::swfs::mount_resources::MountResources;
use lore_revision::fs::swfs::mount_resources::SwfsExecutionToken;
use lore_revision::fs::swfs::paths::MountPath;
use lore_revision::fs::swfs::paths::RelativePathKey;
use lore_revision::fs::swfs::paths::SwfsPath;
use lore_revision::fs::swfs::served_tree::ServedTree;
use lore_revision::fs::swfs::state::source_only_files;

use super::listing_fixture::Held;
use super::listing_fixture::in_context;
use super::listing_fixture::node;
use super::listing_fixture::revision_state;
use super::listing_fixture::test_repository;

const UPDATE_NAME: u32 = 0x406;
const DELETED: u32 = 0x40a;

/// The modified list's entry for a file renamed to `path` that SWFS reads at `source`, or at its
/// own path where `source` is `None`.
fn renamed(path: &str, source: Option<&str>) -> FrozenFile {
    FrozenFile {
        path: path.to_string(),
        mod_flags: UPDATE_NAME,
        file_index: 2,
        size: 0,
        time_create: 5,
        time_write: 7,
        is_directory: false,
        source_path: source.map(str::to_string),
    }
}

#[test]
fn the_list_swfs_hands_out_carries_a_moved_files_source_path() {
    let path = CString::new(r"\b.txt").expect("a path");
    let source = CString::new(r"\a.txt").expect("a path");
    // SAFETY: an `SWFSFile` is integers and pointers, for which zero is a value.
    let mut file: SWFSFile = unsafe { std::mem::zeroed() };
    file.path = path.as_ptr().cast_mut();
    file.source_path = source.as_ptr().cast_mut();
    file.mod_flags = UPDATE_NAME;
    let mut collector = FrozenListCollector::default();

    // SAFETY: the list is the one file, whose paths are NUL-terminated.
    unsafe {
        collector.on_callback(
            std::ptr::from_mut(&mut file).cast(),
            size_of::<SWFSFile>(),
            std::ptr::null_mut(),
        );
    }

    let files = collector.into_files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].source_path.as_deref(), Some(r"\a.txt"));
}

#[test]
fn a_source_path_names_where_a_listed_file_is_read_and_a_deletion_has_none() {
    let mut deleted = renamed(r"\gone.txt", Some(r"\ignored.txt"));
    deleted.mod_flags = DELETED;
    let listed = [
        renamed(r"\Dir\B.txt", Some(r"\a.txt")),
        renamed(r"\own.txt", None),
        deleted,
    ];

    assert_eq!(
        source_paths_in(&listed).collect::<Vec<_>>(),
        [("dir/b.txt".to_string(), "a.txt".to_string())]
    );
}

/// The paths and flags of thaw entries.
fn entries(files: &[SwfsFile]) -> Vec<(String, u32)> {
    files
        .iter()
        .map(|file| {
            let file = file.file();
            // SAFETY: an entry owns its NUL-terminated path.
            let path = unsafe { CStr::from_ptr(file.path) };
            (path.to_string_lossy().into_owned(), file.mod_flags)
        })
        .collect()
}

#[tokio::test]
async fn a_thaw_names_a_moved_files_source_path_where_the_source_changes_there() {
    // Boxed: the test holds two revisions' trees and the thaw's entries across its awaits.
    Box::pin(in_context(async {
        let repository = test_repository().await;
        let before = revision_state(
            &repository,
            &[
                ("changed.txt", Held::File(b"before")),
                ("gone.txt", Held::File(b"before")),
                ("removed.txt", Held::File(b"before")),
                ("same.txt", Held::File(b"same")),
                ("written.txt", Held::File(b"before")),
            ],
        )
        .await;
        let after = revision_state(
            &repository,
            &[
                ("changed.txt", Held::File(b"after")),
                ("same.txt", Held::File(b"same")),
                ("written.txt", Held::File(b"after")),
                ("made.txt", Held::File(b"after")),
            ],
        )
        .await;
        let described = ServedTree::new(repository.clone(), Some(before), Vec::new());
        let served = ServedTree::new(repository, Some(after), Vec::new());
        let listed = [
            renamed(r"\moved\changed.txt", Some(r"\changed.txt")),
            renamed(r"\moved\gone.txt", Some(r"\gone.txt")),
            // Removed by the operation, which the thaw does not name: the mount holds nothing
            // there once the file is moved away.
            renamed(r"\moved\removed.txt", Some(r"\removed.txt")),
            renamed(r"\moved\same.txt", Some(r"\same.txt")),
            renamed(r"\moved\written.txt", Some(r"\written.txt")),
            // Read at a path the mount never described a file at: nothing there is the file's.
            renamed(r"\moved\made.txt", Some(r"\made.txt")),
            renamed(r"\own.txt", None),
        ];
        // The thaw names this path already, spelled as the operation wrote it.
        let mut named = vec![node("Written.txt")];
        let mut files = Vec::new();
        let mount = TempDir::new("swfs-moved-source");

        source_only_files(
            &mut files,
            &mut named,
            &listed,
            &described,
            &served,
            mount.path(),
            &DashSet::new(),
        )
        .await
        .expect("naming the source paths");

        assert_eq!(
            entries(&files),
            [
                (r"\changed.txt".to_string(), SWFSThawFlag_SourceOnly),
                (r"\gone.txt".to_string(), SWFSThawFlag_SourceOnly),
                (r"\removed.txt".to_string(), SWFSThawFlag_SourceOnly),
            ]
        );
    }))
    .await;
}

/// The modified list's entry for a directory moved to `path` that SWFS reads the files of at
/// `source`.
fn moved_directory(path: &str, source: &str) -> FrozenFile {
    FrozenFile {
        is_directory: true,
        ..renamed(path, Some(source))
    }
}

#[tokio::test]
async fn a_thaw_names_the_source_paths_that_change_below_a_moved_directory_and_describes_none() {
    // Boxed: the test holds two revisions' trees and the thaw's entries across its awaits.
    Box::pin(in_context(async {
        let repository = test_repository().await;
        let before = revision_state(
            &repository,
            &[
                ("dir/changed.txt", Held::File(b"before")),
                ("dir/made_again.txt", Held::File(b"before")),
                ("dir/removed.txt", Held::File(b"before")),
                ("dir/same.txt", Held::File(b"same")),
                ("dir/sub/removed.txt", Held::File(b"before")),
                ("other/changed.txt", Held::File(b"before")),
            ],
        )
        .await;
        let after = revision_state(
            &repository,
            &[
                ("dir/changed.txt", Held::File(b"after")),
                ("dir/made.txt", Held::File(b"after")),
                ("dir/made_again.txt", Held::File(b"after")),
                ("dir/same.txt", Held::File(b"same")),
                ("other/changed.txt", Held::File(b"after")),
            ],
        )
        .await;
        let described = ServedTree::new(repository.clone(), Some(before), Vec::new());
        let served = ServedTree::new(repository, Some(after), Vec::new());
        // SWFS lists the moved directory alone, and reads each file below it at the directory's
        // source path and the rest of the file's own.
        let listed = [moved_directory(r"\moved", r"\Dir")];
        let written = DashSet::new();
        for path in [
            "dir/changed.txt",
            "dir/made.txt",
            "dir/made_again.txt",
            "dir/removed.txt",
            "dir/same.txt",
            "dir/sub",
            "dir/sub/removed.txt",
            // Not below the moved directory.
            "other/changed.txt",
        ] {
            written.insert(RelativePathKey(node(path)));
        }
        // The mount holds a file the user made where one of the moved files was.
        let mount = TempDir::new("swfs-moved-source");
        std::fs::create_dir(mount.path().join("dir")).expect("the directory made again");
        std::fs::write(mount.path().join("dir/made_again.txt"), b"the user's")
            .expect("the file made again");
        // What the thaw describes: the paths the revision holds a file at.
        let mut named = Vec::new();
        let mut files = Vec::new();
        for path in [
            "dir/changed.txt",
            "dir/made.txt",
            "dir/made_again.txt",
            "other/changed.txt",
        ] {
            let name = CString::new(format!(r"\{}", path.replace('/', r"\"))).expect("a path");
            files.push(SwfsFile::new(name, &FileInfo::NotExist, None).expect("an entry"));
            named.push(node(path));
        }

        source_only_files(
            &mut files,
            &mut named,
            &listed,
            &described,
            &served,
            mount.path(),
            &written,
        )
        .await
        .expect("naming the source paths");

        // The moved file read at `dir/changed.txt` would take the revision's file from an entry
        // that describes the path, so the path is named as source-only instead.
        assert_eq!(
            entries(&files),
            [
                (r"\dir\made.txt".to_string(), 0),
                (r"\dir\made_again.txt".to_string(), 0),
                (r"\other\changed.txt".to_string(), 0),
                (r"\dir\changed.txt".to_string(), SWFSThawFlag_SourceOnly),
                (r"\dir\removed.txt".to_string(), SWFSThawFlag_SourceOnly),
                (r"\dir\sub\removed.txt".to_string(), SWFSThawFlag_SourceOnly),
            ]
        );
        assert_eq!(
            named,
            [
                node("dir/made.txt"),
                node("dir/made_again.txt"),
                node("other/changed.txt"),
            ]
        );
    }))
    .await;
}

#[tokio::test]
async fn a_moved_files_source_path_below_a_moved_directorys_is_named_once() {
    // Boxed: the test holds two revisions' trees and the thaw's entries across its awaits.
    Box::pin(in_context(async {
        let repository = test_repository().await;
        let before = revision_state(&repository, &[("dir/gone.txt", Held::File(b"before"))]).await;
        let after = revision_state(&repository, &[("other.txt", Held::File(b"after"))]).await;
        let described = ServedTree::new(repository.clone(), Some(before), Vec::new());
        let served = ServedTree::new(repository, Some(after), Vec::new());
        // The user moved the file out of the directory, then moved the directory.
        let listed = [
            renamed(r"\kept.txt", Some(r"\dir\gone.txt")),
            moved_directory(r"\moved", r"\dir"),
        ];
        let written = DashSet::new();
        written.insert(RelativePathKey(node("dir/gone.txt")));
        let mut named = Vec::new();
        let mut files = Vec::new();
        let mount = TempDir::new("swfs-moved-source");

        source_only_files(
            &mut files,
            &mut named,
            &listed,
            &described,
            &served,
            mount.path(),
            &written,
        )
        .await
        .expect("naming the source paths");

        assert_eq!(
            entries(&files),
            [(r"\dir\gone.txt".to_string(), SWFSThawFlag_SourceOnly)]
        );
    }))
    .await;
}

/// Reads the start of the file at `path` as SWFS asks for it, as a file the user moved where
/// `moved`.
async fn read_through_callback(interface: &SwfsInterface, path: &CString, moved: bool) -> Vec<u8> {
    // SAFETY: an `SWFSFile` is integers and pointers, for which zero is a value.
    let mut file: SWFSFile = unsafe { std::mem::zeroed() };
    file.path = path.as_ptr().cast_mut();
    if moved {
        file.mod_flags = SWFSReadFlag_MovedSource;
    }
    let mut buffer = [0u8; 32];
    let mut requests = [SWFSReadRequest {
        file: &raw mut file,
        out_buffer: buffer.as_mut_ptr().cast(),
        read_offset: 0,
        num_bytes_to_read: buffer.len() as u64,
        num_bytes_read: u64::MAX,
    }];
    interface
        .answer_reads(SwfsExecutionToken::for_test(), &mut requests)
        .await;
    buffer[..requests[0].num_bytes_read as usize].to_vec()
}

/// Has the mount describe what it serves, as a thaw that happened does.
fn describe_served(resources: &MountResources) {
    resources.begin_describing(resources.served_tree());
    resources.end_describing();
}

#[tokio::test]
async fn a_read_is_answered_as_the_mount_last_described_the_file_until_a_thaw_describes_more() {
    const DESCRIBED: &[u8] = b"as last described";
    const LOADED: &[u8] = b"loaded since";
    // Boxed: the test holds the mount's resources and its read buffers across its awaits.
    Box::pin(in_context(async {
        let mount = TempDir::new("swfs-moved-source");
        let repository = test_repository().await;
        let described = revision_state(&repository, &[("a.txt", Held::File(DESCRIBED))]).await;
        let loaded = revision_state(&repository, &[("a.txt", Held::File(LOADED))]).await;
        let mount_path = MountPath::new(&mount.path().join("mount")).expect("a mount path");
        let resources =
            MountResources::for_test(repository.clone(), Some(described), mount_path).await;
        describe_served(&resources);
        // An operation loads the state it is about to describe before its thaw.
        resources.serve_for_test(ServedTree::new(repository, Some(loaded), Vec::new()));
        let interface = SwfsInterface::unmounted(resources);
        let path = CString::new(r"\a.txt").expect("a path");

        assert_eq!(
            read_through_callback(&interface, &path, false).await,
            DESCRIBED
        );
        assert_eq!(
            read_through_callback(&interface, &path, true).await,
            DESCRIBED
        );

        describe_served(interface.resources());

        assert_eq!(
            read_through_callback(&interface, &path, false).await,
            LOADED
        );
    }))
    .await;
}

/// The entries of the mount's root as SWFS is given them: name, whether a directory, and size.
async fn listed(interface: &SwfsInterface) -> Vec<(String, bool, u64)> {
    interface
        .resources()
        .enumerate_directory(SwfsExecutionToken::for_test(), SwfsPath(r"\"))
        .await
        .expect("listing the root")
        .entries()
}

#[tokio::test]
async fn a_directory_is_listed_as_the_mount_last_described_it_until_a_thaw_describes_more() {
    const DESCRIBED: &[u8] = b"as last described";
    const LOADED: &[u8] = b"loaded";
    // Boxed: the test holds the mount's resources and its listings across its awaits.
    Box::pin(in_context(async {
        let mount = TempDir::new("swfs-moved-source");
        let repository = test_repository().await;
        let described = revision_state(&repository, &[("a.txt", Held::File(DESCRIBED))]).await;
        let loaded = revision_state(&repository, &[("a.txt", Held::File(LOADED))]).await;
        let mount_path = MountPath::new(&mount.path().join("mount")).expect("a mount path");
        let resources =
            MountResources::for_test(repository.clone(), Some(described), mount_path).await;
        describe_served(&resources);
        // An operation loads the state it is about to describe before its thaw.
        resources.serve_for_test(ServedTree::new(repository, Some(loaded), Vec::new()));
        let interface = SwfsInterface::unmounted(resources);
        let as_described = [("a.txt".to_string(), false, DESCRIBED.len() as u64)];
        let as_loaded = [("a.txt".to_string(), false, LOADED.len() as u64)];

        assert_eq!(listed(&interface).await, as_described);

        // From before the thaw is asked for, as a read is.
        let resources = interface.resources();
        resources.begin_describing(resources.served_tree());

        assert_eq!(listed(&interface).await, as_loaded);

        resources.abandon_describing();

        assert_eq!(listed(&interface).await, as_described);
    }))
    .await;
}

/// The mount as it is while an operation asks SWFS for its thaw: it described `a.txt` as
/// `described`, and has loaded it as `loaded`, which the thaw describes.
async fn asking_for_a_thaw(
    mount: &TempDir,
    described: &[u8],
    loaded: &[u8],
) -> std::sync::Arc<SwfsInterface> {
    let repository = test_repository().await;
    let before = revision_state(&repository, &[("a.txt", Held::File(described))]).await;
    let after = revision_state(&repository, &[("a.txt", Held::File(loaded))]).await;
    let mount_path = MountPath::new(&mount.path().join("mount")).expect("a mount path");
    let resources = MountResources::for_test(repository.clone(), Some(before), mount_path).await;
    describe_served(&resources);
    resources.serve_for_test(ServedTree::new(repository, Some(after), Vec::new()));
    resources.begin_describing(resources.served_tree());
    SwfsInterface::unmounted(resources)
}

/// SWFS applies a thaw on a thread of its own, so a file the thaw refreshed can be read before
/// `swfsThaw` returns: the mount answers from what the thaw describes from before it asks. The
/// copies SWFS makes of moved files are read before the thaw is taken, and say they are a moved
/// file's.
#[tokio::test]
async fn while_a_thaw_is_asked_for_only_a_moved_files_read_is_answered_as_described_before() {
    const DESCRIBED: &[u8] = b"as described before";
    const LOADED: &[u8] = b"as the thaw describes";
    // Boxed: the test holds the mount's resources and its read buffers across its awaits.
    Box::pin(in_context(async {
        let mount = TempDir::new("swfs-moved-source");
        let interface = asking_for_a_thaw(&mount, DESCRIBED, LOADED).await;
        let path = CString::new(r"\a.txt").expect("a path");

        assert_eq!(
            read_through_callback(&interface, &path, false).await,
            LOADED
        );
        assert_eq!(
            read_through_callback(&interface, &path, true).await,
            DESCRIBED
        );

        // The thaw happened: the moved files it named have bytes of their own, and one still
        // read here is read as described.
        interface.resources().end_describing();

        assert_eq!(
            read_through_callback(&interface, &path, false).await,
            LOADED
        );
        assert_eq!(read_through_callback(&interface, &path, true).await, LOADED);
    }))
    .await;
}

#[tokio::test]
async fn a_thaw_that_does_not_happen_leaves_reads_answered_as_described_before() {
    const DESCRIBED: &[u8] = b"as described before";
    const LOADED: &[u8] = b"as the thaw describes";
    // Boxed: the test holds the mount's resources and its read buffers across its awaits.
    Box::pin(in_context(async {
        let mount = TempDir::new("swfs-moved-source");
        let interface = asking_for_a_thaw(&mount, DESCRIBED, LOADED).await;
        let path = CString::new(r"\a.txt").expect("a path");

        interface.resources().abandon_describing();

        assert_eq!(
            read_through_callback(&interface, &path, false).await,
            DESCRIBED
        );
        assert_eq!(
            read_through_callback(&interface, &path, true).await,
            DESCRIBED
        );
    }))
    .await;
}
