// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixtures build filesystem state directly; what these test is how the primitives read it.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::FragmentFlags;
use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::fs::os::*;
use lore_revision::infer::ConflictMarkers;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::WrittenTime;
use lore_revision::runtime::Cancellation;
use lore_revision::util::path::RelativePath;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::helper::cancellable_test_execution;
use crate::helper::case_insensitive;
use crate::helper::in_place;
use crate::repository::test_helpers::file_node;
use crate::repository::test_helpers::store_fragment;
use crate::repository::test_helpers::stored_as_list;
use crate::repository::test_helpers::working_tree_repository;

fn temp_dir() -> lore_base::test_util::TempDir {
    lore_base::test_util::TempDir::new("lore-fs-os-test-")
}

/// An operation rooted at `root`, which is what a caller names its paths against.
async fn os_operation(root: &Path) -> Arc<InstanceWriteOperationImpl> {
    FilesystemProvider::begin_operation(&OsFilesystem::new(root))
        .await
        .expect("beginning an operation over the OS filesystem")
}

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("relative path")
}

/// An empty directory of its own on a filesystem other than the one holding `beside`, or
/// `None` where the machine offers no second one. `/dev/shm` is the tmpfs a Linux system
/// mounts apart from the one temporary directories come from.
///
/// Named per call, the tests sharing a process and running at the same time, and per process,
/// a previous run having left one behind where it failed. The caller removes it: it lies
/// outside the temporary directory that would have.
#[cfg(target_os = "linux")]
fn second_filesystem_directory(beside: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    static TAKEN: AtomicUsize = AtomicUsize::new(0);

    let shm = Path::new("/dev/shm");
    if std::fs::metadata(shm).ok()?.dev() == std::fs::metadata(beside).ok()?.dev() {
        return None;
    }
    let directory = shm.join(format!(
        "lore-fs-os-test-{}-{}",
        std::process::id(),
        TAKEN.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).ok()?;
    Some(directory)
}

/// What the lookup answers where the platform has one, and `None` where it
/// has not — macOS can say nothing about a case variation short of the
/// directory read this exists to avoid, so every expectation collapses to that
/// there.
fn verdict(held: bool) -> Option<bool> {
    cfg!(any(target_os = "linux", target_family = "windows")).then_some(held)
}

#[tokio::test]
async fn list_path_yields_a_directory_listing() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("child"), b"data").expect("write child");

    let PathListingResult::Directory { mut listing } =
        list_path(dir.path().to_path_buf()).await.expect("listing")
    else {
        panic!("a directory must list");
    };
    let mut names = Vec::new();
    while let Some(item) = listing.next().await {
        if let Some(item) = item.expect("entry name") {
            names.push(item.name);
        }
    }
    assert_eq!(names, vec!["child".to_string()]);
}

/// A directory listing describes each symbolic link itself, including links whose targets do not
/// exist, rather than following or skipping the link.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_listing_yields_links_by_their_own_names() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("target"), b"data").expect("write target");
    std::fs::create_dir(dir.path().join("target_dir")).expect("create target directory");
    std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("link"))
        .expect("link the target");
    std::os::unix::fs::symlink(dir.path().join("target_dir"), dir.path().join("dir_link"))
        .expect("link the target directory");
    std::os::unix::fs::symlink("missing", dir.path().join("dangling"))
        .expect("make a dangling link");

    let PathListingResult::Directory { mut listing } =
        list_path(dir.path().to_path_buf()).await.expect("listing")
    else {
        panic!("a directory must list");
    };
    let mut names = Vec::new();
    while let Some(item) = listing.next().await {
        if let Some(item) = item.expect("entry name") {
            names.push(item.name);
        }
    }
    names.sort();
    assert_eq!(
        names,
        vec![
            "dangling".to_string(),
            "dir_link".to_string(),
            "link".to_string(),
            "target".to_string(),
            "target_dir".to_string(),
        ]
    );

    let PathListingResult::File { item } = list_path(dir.path().join("dir_link"))
        .await
        .expect("listing a directory link")
    else {
        panic!("a directory link must be listed as a link entry");
    };
    assert!(matches!(
        item.info,
        FileInfo::Symlink {
            target_exists: true,
            ..
        }
    ));
}

#[cfg(target_family = "unix")]
#[tokio::test]
async fn file_info_of_a_link_outside_the_repository_does_not_follow_it() {
    let root = temp_dir();
    let outside = temp_dir();
    std::fs::create_dir(outside.path().join("target")).expect("create external target");
    std::os::unix::fs::symlink(outside.path().join("target"), root.path().join("link"))
        .expect("link outside the repository");

    let operation = os_operation(root.path()).await;

    assert!(matches!(
        operation
            .file_info(&relative("link"))
            .await
            .expect("link info"),
        FileInfo::Symlink {
            target_exists: false,
            ..
        }
    ));
}

#[cfg(target_family = "unix")]
#[tokio::test]
async fn preflight_checks_file_and_directory_symbolic_links_without_leaving_entries() {
    let dir = temp_dir();
    OsFilesystem::new(dir.path())
        .begin_operation()
        .preflight_symlinks(true, true)
        .await
        .expect("the filesystem holds both symlink kinds");
    assert_eq!(
        std::fs::read_dir(dir.path())
            .expect("list the probe directory")
            .count(),
        0
    );
}

/// Stored target text is validated purely lexically, never by following the disk: relative,
/// `/`-separated, every `..` ahead of every name and no more `..` than the link's depth, and no
/// reserved or device name. Valid text that names no node is accepted, as a broken link.
#[cfg(target_family = "unix")]
#[test]
fn stored_link_targets_are_validated_lexically() {
    use lore_revision::util::symlink::validate_stored_text;

    let dir = temp_dir();
    let root = dir.path();
    std::fs::create_dir(root.join("nested")).expect("create nested directory");

    // A link directly below the root has depth 0, one in `nested` has depth 1.
    assert!(validate_stored_text(root, &root.join("alias"), "target").is_ok());
    assert!(validate_stored_text(root, &root.join("alias"), ".").is_ok());
    assert!(validate_stored_text(root, &root.join("nested").join("up"), "../target").is_ok());
    assert!(validate_stored_text(root, &root.join("nested").join("up"), "..").is_ok());
    assert!(validate_stored_text(root, &root.join("nested").join("up"), "missing").is_ok());
    assert!(validate_stored_text(root, &root.join("nested").join("up"), "missing/child").is_ok());
    assert!(validate_stored_text(root, &root.join("alias"), "TARGET").is_ok());
    assert!(
        validate_stored_text(
            root,
            &root.join("vendor").join("dir").join("x"),
            "../../target"
        )
        .is_ok()
    );

    let refused = |link: &std::path::Path, text: &str| {
        assert_eq!(
            validate_stored_text(root, link, text)
                .expect_err("invalid text is refused")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    };
    refused(&root.join("alias"), "/absolute/target");
    refused(&root.join("alias"), "../outside");
    refused(&root.join("nested").join("up"), "../../outside");
    refused(&root.join("nested").join("up"), "missing/../../outside");
    refused(&root.join("nested").join("up"), "up/..");
    refused(&root.join("alias"), "missing/.lore/child");
    refused(&root.join("alias"), ".lore/private");
    refused(&root.join("alias"), ".urc/private");
    refused(&root.join("alias"), "a//b");
    refused(&root.join("alias"), "a/");
    refused(&root.join("alias"), "a/./b");
    refused(&root.join("alias"), "CON");
    refused(&root.join("alias"), "com1.txt");
    refused(&root.join("alias"), "LPT9");
    refused(&root.join("alias"), "a\\b");
    refused(&root.join("alias"), "C:/target");
    refused(&root.join("alias"), "trail.");
    refused(&root.join("alias"), "with\nnewline");
    refused(&root.join("alias"), &"x".repeat(1024));
}

/// A link read from disk contributes its text without being followed: relative text as written,
/// absolute text below the instance root turned relative, and text from anywhere else refused.
#[cfg(target_family = "unix")]
#[test]
fn listed_link_targets_are_read_lexically_without_following() {
    let dir = temp_dir();
    let root = dir.path();
    std::fs::create_dir_all(root.join("nested").join("dir")).expect("create nested directory");
    std::fs::write(root.join("target"), b"parent").expect("write parent target");
    std::os::unix::fs::symlink("../target", root.join("nested").join("dir").join("inside"))
        .expect("make a relative link");
    std::os::unix::fs::symlink(
        "../../../outside",
        root.join("nested").join("dir").join("outside"),
    )
    .expect("make a link that climbs past the boundary");
    std::os::unix::fs::symlink(root.join("target"), root.join("absolute"))
        .expect("make an absolute link inside the instance");
    let outside = temp_dir();
    std::os::unix::fs::symlink(outside.path().join("target"), root.join("crossing"))
        .expect("make a link outside the instance");

    assert_eq!(
        read_stored_link_text(root, &root.join("nested").join("dir").join("inside"))
            .expect("a relative link reads its text"),
        "../target"
    );
    // From depth 2, climbing exactly to the boundary is valid: `../../target` names the
    // boundary's own `target`.
    std::os::unix::fs::symlink(
        "../../target",
        root.join("nested").join("dir").join("to_root"),
    )
    .expect("make a link to the boundary root's target");
    assert_eq!(
        read_stored_link_text(root, &root.join("nested").join("dir").join("to_root"))
            .expect("a link that climbs exactly to the boundary is valid"),
        "../../target"
    );
    assert_eq!(
        read_stored_link_text(root, &root.join("absolute"))
            .expect("an absolute link inside the instance"),
        "target"
    );
    assert_eq!(
        read_stored_link_text(root, &root.join("nested").join("dir").join("outside"))
            .expect_err("a link that climbs past its boundary is refused")
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        read_stored_link_text(root, &root.join("crossing"))
            .expect_err("a link outside the instance is refused")
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

/// A name a listing can yield that has no text spelling: bytes that are not UTF-8 on unix, an
/// unpaired surrogate on Windows.
#[cfg(target_family = "unix")]
fn name_that_is_not_text() -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt as _;

    std::ffi::OsString::from_vec(vec![0xff])
}

#[cfg(target_family = "windows")]
fn name_that_is_not_text() -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt as _;

    std::ffi::OsString::from_wide(&[0xd800])
}

/// A name that is not text is reported, and named lossily in the report, rather than passed
/// over: it hashes to a node the tree does not hold, so nothing can be done with it that is
/// not a guess.
///
/// The entry is assembled rather than read off a disk so this runs wherever the crate builds.
/// A filesystem enforcing UTF-8 -- ZFS with `utf8only=on`, APFS -- refuses to create such a
/// name at all, which leaves
/// [`crate::fs::filesystem_provider::a_name_that_is_not_text_is_reported`], the
/// end-to-end cover over a real listing, with nothing to list there.
#[test]
fn a_listed_name_that_is_not_text_is_reported() {
    let dir = temp_dir();
    let path = dir.path().join("named");
    std::fs::write(&path, b"data").expect("write file");
    // A real file's metadata: an entry carrying none, or naming neither a file nor a
    // directory, is passed over before its name is read.
    let metadata = std::fs::metadata(&path).expect("read metadata");

    let listed = file_list_item(Ok(lore_io::DirEntry {
        file_name: name_that_is_not_text(),
        metadata: Some(lore_io::Stat::from(&metadata)),
        is_symlink: false,
        link_target: None,
    }));

    let Err(error) = listed else {
        panic!("a name with no text spelling must be reported, not listed");
    };
    assert!(
        error.to_string().contains('\u{fffd}'),
        "the report names the entry lossily, not by a spelling it does not have: {error}"
    );
}

#[tokio::test]
async fn list_path_describes_a_file_by_its_own_name() {
    let dir = temp_dir();
    let path = dir.path().join("lonely.txt");
    std::fs::write(&path, b"data").expect("write file");

    let PathListingResult::File { item } = list_path(path).await.expect("listing") else {
        panic!("a file must be described, not listed");
    };
    assert_eq!(item.name, "lonely.txt");
    assert_eq!(item.info.size(), 4);
}

#[tokio::test]
async fn list_path_reports_a_missing_path() {
    let dir = temp_dir();
    assert!(
        list_path(dir.path().join("absent"))
            .await
            .expect("listing")
            .is_not_found(),
        "a missing path is neither a file nor a directory"
    );
}

/// The distinction the whole thing rests on: this answers for the case
/// variation asked about, where `Path::exists` answers for the file whatever
/// it is called. A case-insensitive filesystem finds the file under either name,
/// and must still say no to the one it does not hold.
#[tokio::test]
async fn a_name_is_held_only_in_the_case_variation_on_disk() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    std::fs::write(dir.path().join("Test.file"), b"").expect("write file");

    assert_eq!(
        operation.holds_name_exactly(&relative("Test.file")).await,
        verdict(true)
    );
    assert_eq!(
        operation.holds_name_exactly(&relative("test.FILE")).await,
        verdict(false),
        "a case variation the filesystem does not hold is not a match, whether or not it would find the file"
    );
    assert_eq!(
        operation.holds_name_exactly(&relative("other.file")).await,
        verdict(false)
    );
    assert_eq!(
        operation.holds_name_exactly(&relative("Test.file.")).await,
        Some(false),
        "no node may be named with a trailing dot, so every platform holds it in no spelling"
    );
    assert_eq!(
        operation
            .holds_name_exactly(&relative("absent/Test.file"))
            .await,
        verdict(false),
        "a missing directory holds nothing"
    );
}

/// A directory is what most components resolve to, and the lookup has to
/// answer for one as readily as for a file.
#[tokio::test]
async fn a_directory_name_is_held() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir(dir.path().join("Assets")).expect("create dir");

    assert_eq!(
        operation.holds_name_exactly(&relative("Assets")).await,
        verdict(true)
    );
}

#[tokio::test]
async fn names_answers_with_the_case_variation_it_was_given() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("Test.file"), b"").expect("write file");
    let operation = os_operation(dir.path()).await;

    assert_eq!(
        operation
            .names_folding_to(&relative(""), "Test.file")
            .await
            .expect("a name the filesystem holds must resolve"),
        vec!["Test.file".to_string()]
    );
}

/// The reason the member exists: a caller holding a name in one case needs the one the
/// filesystem kept. The directory is read and the names folded rather than looked up, so the
/// case variation on disk is reported whether or not the filesystem would itself have found
/// the file under the one asked about.
#[tokio::test]
async fn names_answers_with_the_stored_case_variation() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("Test.file"), b"").expect("write file");
    let operation = os_operation(dir.path()).await;

    assert_eq!(
        operation
            .names_folding_to(&relative(""), "test.FILE")
            .await
            .expect("a case variation must resolve"),
        vec!["Test.file".to_string()]
    );
}

#[tokio::test]
async fn names_reports_a_name_that_is_not_there_in_any_case() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("Test.file"), b"").expect("write file");
    let operation = os_operation(dir.path()).await;

    assert!(
        operation
            .names_folding_to(&relative(""), "other.file")
            .await
            .expect("reading the directory must succeed")
            .is_empty(),
        "a name no case variation of which is there must not resolve"
    );
}

/// Win32 trims trailing dots and spaces from a path before it looks it up, so asking about a
/// name with one can be answered about the neighbouring name. That is a different file, and
/// must not be reported as a case variation of the name asked about.
#[tokio::test]
async fn names_does_not_answer_with_a_neighbouring_name() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("Test.file"), b"").expect("write file");
    let operation = os_operation(dir.path()).await;

    assert!(
        operation
            .names_folding_to(&relative(""), "Test.file.")
            .await
            .expect("reading the directory must succeed")
            .is_empty(),
        "a trailing dot names a file that is not there"
    );
}

/// A link is a spelling the repository holds, so it is reported as a case variation even where
/// its name is the only thing that folds to the one asked about.
#[tokio::test]
#[cfg(target_family = "unix")]
async fn names_reports_a_link() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("target"), b"").expect("write target");
    std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("Test.file"))
        .expect("create link");
    let operation = os_operation(dir.path()).await;

    assert_eq!(
        operation
            .names_folding_to(&relative(""), "test.file")
            .await
            .expect("reading the directory must succeed"),
        vec!["Test.file".to_string()],
        "a link must be reported as a case variation"
    );
}

/// Every variation comes back, the exact one among them: resolving the ambiguity is the
/// caller's to do, and one that has to tell a collision from a resolution needs to see both.
/// Only a case-sensitive filesystem can hold the two files this needs.
#[tokio::test]
async fn names_reports_every_case_variation_that_coexists() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    std::fs::write(dir.path().join("Test.file"), b"").expect("write Test.file");
    std::fs::write(dir.path().join("test.file"), b"").expect("write test.file");
    let operation = os_operation(dir.path()).await;

    for asked in ["TEST.FILE", "test.file"] {
        let mut found = operation
            .names_folding_to(&relative(""), asked)
            .await
            .expect("the variations must resolve");
        found.sort();
        assert_eq!(
            found,
            vec!["Test.file".to_string(), "test.file".to_string()],
            "asking about {asked} must report every case variation, not pick one"
        );
    }
}

/// A file lands on the name even where the name is taken, replacing what was there.
#[tokio::test]
async fn rename_replaces_the_file_at_the_destination() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("from"), b"carried").expect("write source");
    std::fs::write(dir.path().join("to"), b"replaced").expect("write destination");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect("the move must land");

    assert_eq!(
        b"carried".to_vec(),
        std::fs::read(dir.path().join("to")).expect("read destination")
    );
    assert!(!dir.path().join("from").exists(), "the source must be gone");
}

/// Text is diffable and an opaque format is not, read through the content the operation names
/// at the path.
#[tokio::test]
async fn infer_is_diffable_reads_the_content_at_the_path() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("text"), b"one\ntwo\n").expect("write text");
    std::fs::write(dir.path().join("opaque"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        .expect("write opaque");
    let operation = os_operation(dir.path()).await;

    assert!(
        operation
            .infer_is_diffable(&relative("text"))
            .await
            .expect("reading the content must succeed")
    );
    assert!(
        !operation
            .infer_is_diffable(&relative("opaque"))
            .await
            .expect("reading the content must succeed")
    );
}

/// Content that is not there is not diffable, there being nothing to diff.
#[tokio::test]
async fn infer_is_diffable_reports_content_that_is_not_there() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;

    assert!(
        !operation
            .infer_is_diffable(&relative("absent"))
            .await
            .expect("an unreadable path is an answer, not a failure")
    );
}

/// Conflict markers are read from the content the operation names at the path, and a path
/// holding no file holds none.
#[tokio::test]
async fn infer_is_conflicted_reads_the_content_at_the_path() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            std::fs::write(
                dir.path().join("marked"),
                b"clean line\n<<<<<<< ours\nmore\n",
            )
            .expect("write marked");
            std::fs::write(dir.path().join("clean"), b"one\ntwo\n").expect("write clean");
            let operation = os_operation(dir.path()).await;

            assert_eq!(
                operation
                    .infer_is_conflicted(&relative("marked"))
                    .await
                    .expect("reading the content must succeed"),
                ConflictMarkers::Present
            );
            assert_eq!(
                operation
                    .infer_is_conflicted(&relative("clean"))
                    .await
                    .expect("reading the content must succeed"),
                ConflictMarkers::Absent
            );
            assert_eq!(
                operation
                    .infer_is_conflicted(&relative("absent"))
                    .await
                    .expect("a path holding no file is an answer, not a failure"),
                ConflictMarkers::NoFile
            );
        })
        .await;
}

/// A file is not moved onto a directory: the rename is refused as unsupported and both keep what
/// they hold.
#[tokio::test]
async fn rename_refuses_a_file_onto_a_directory() {
    let dir = temp_dir();
    let file = dir.path().join("file");
    let directory = dir.path().join("directory");
    std::fs::write(&file, b"kept").expect("write the file");
    std::fs::create_dir(&directory).expect("create the directory");
    std::fs::write(directory.join("entry"), b"kept").expect("write the entry");

    let refused = rename_unifying(&file, &directory, HeldFiles::Kept)
        .await
        .expect_err("a file is not moved onto a directory");

    assert_eq!(std::io::ErrorKind::Unsupported, refused.kind());
    assert_eq!(Some(b"kept".to_vec()), std::fs::read(&file).ok());
    assert_eq!(
        Some(b"kept".to_vec()),
        std::fs::read(directory.join("entry")).ok()
    );
}

/// A directory is not moved onto a file on Unix, whose rename refuses it: the rename is refused as
/// unsupported and both keep what they hold.
#[tokio::test]
#[cfg(unix)]
async fn rename_refuses_a_directory_onto_a_file() {
    let dir = temp_dir();
    let file = dir.path().join("file");
    let directory = dir.path().join("directory");
    std::fs::write(&file, b"kept").expect("write the file");
    std::fs::create_dir(&directory).expect("create the directory");
    std::fs::write(directory.join("entry"), b"kept").expect("write the entry");

    let refused = rename_unifying(&directory, &file, HeldFiles::Kept)
        .await
        .expect_err("a directory is not moved onto a file");

    assert_eq!(std::io::ErrorKind::Unsupported, refused.kind());
    assert_eq!(Some(b"kept".to_vec()), std::fs::read(&file).ok());
    assert_eq!(
        Some(b"kept".to_vec()),
        std::fs::read(directory.join("entry")).ok()
    );
}

/// [`relative`] for a path below the operation root `/`, which holds both the temporary
/// directory and `/dev/shm` without passing through a symbolic link.
#[cfg(target_os = "linux")]
fn relative_below_slash(path: &Path) -> RelativePath {
    let below = path.strip_prefix("/").expect("a path below /");
    relative(
        below
            .to_str()
            .expect("a temporary path is text")
            .replace('\\', "/")
            .as_str(),
    )
}

/// A move between two filesystems is no rename, so the content is copied and the source
/// unlinked, whether or not the destination is already taken. The operation is rooted at `/`
/// so both paths lie below one root without passing through a symbolic link.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn rename_carries_a_file_across_filesystems() {
    for occupied in [false, true] {
        let dir = temp_dir();
        let Some(elsewhere) = second_filesystem_directory(dir.path()) else {
            return;
        };
        std::fs::write(elsewhere.join("from"), b"carried").expect("write source");
        if occupied {
            std::fs::write(dir.path().join("to"), b"replaced").expect("write destination");
        }
        let operation = os_operation(Path::new("/")).await;

        let moved = operation
            .rename(
                &relative_below_slash(&elsewhere.join("from")),
                &relative_below_slash(&dir.path().join("to")),
            )
            .await;

        let landed = std::fs::read(dir.path().join("to")).ok();
        let source_left = elsewhere.join("from").exists();
        let _ = std::fs::remove_dir_all(&elsewhere);

        moved.expect("the move must land");
        assert_eq!(
            Some(b"carried".to_vec()),
            landed,
            "the destination must hold the source, occupied {occupied}"
        );
        assert!(!source_left, "the source must be gone, occupied {occupied}");
    }
}

/// A directory crosses a filesystem the same way, its children carried one at a time into a
/// destination created to take them.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn rename_carries_a_directory_across_filesystems() {
    let dir = temp_dir();
    let Some(elsewhere) = second_filesystem_directory(dir.path()) else {
        return;
    };
    std::fs::create_dir_all(elsewhere.join("from").join("nested")).expect("create source");
    std::fs::write(
        elsewhere.join("from").join("nested").join("leaf"),
        b"carried",
    )
    .expect("write nested child");
    let operation = os_operation(Path::new("/")).await;

    let moved = operation
        .rename(
            &relative_below_slash(&elsewhere.join("from")),
            &relative_below_slash(&dir.path().join("to")),
        )
        .await;

    let landed = std::fs::read(dir.path().join("to").join("nested").join("leaf")).ok();
    let source_left = elsewhere.join("from").exists();
    let _ = std::fs::remove_dir_all(&elsewhere);

    moved.expect("the move must land");
    assert_eq!(Some(b"carried".to_vec()), landed);
    assert!(!source_left, "the source must be gone");
}

/// A directory whose name is taken hands its children over one at a time, leaving what the
/// destination already held beside them, and a child whose name is taken too is merged under
/// the same rules rather than refused.
#[tokio::test]
async fn rename_merges_a_directory_into_the_one_at_the_destination() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir_all(from.join("shared")).expect("create source");
    std::fs::create_dir_all(to.join("shared")).expect("create destination");
    std::fs::write(from.join("carried"), b"").expect("write child");
    std::fs::write(to.join("held"), b"").expect("write held child");
    std::fs::write(from.join("shared").join("nested"), b"").expect("write nested child");
    std::fs::write(to.join("shared").join("kept"), b"").expect("write nested held child");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect("the merge must land");

    assert!(to.join("carried").exists());
    assert!(to.join("held").exists());
    assert!(to.join("shared").join("nested").exists());
    assert!(to.join("shared").join("kept").exists());
    assert!(!from.exists(), "the source must be gone");
}

/// A directory merged into the one at the destination replaces no file there: a child file
/// holding the content the destination's file holds is dropped, the destination keeping its own.
#[tokio::test]
async fn rename_merging_a_directory_drops_a_file_the_destination_holds_alike() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir_all(from.join("nested")).expect("create source");
    std::fs::create_dir_all(to.join("nested")).expect("create destination");
    std::fs::write(from.join("nested").join("same"), b"alike").expect("write child");
    std::fs::write(to.join("nested").join("same"), b"alike").expect("write held child");
    std::fs::write(from.join("carried"), b"carried").expect("write carried child");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect("the merge must land");

    assert_eq!(
        Some(b"alike".to_vec()),
        std::fs::read(to.join("nested").join("same")).ok()
    );
    assert_eq!(
        Some(b"carried".to_vec()),
        std::fs::read(to.join("carried")).ok()
    );
    assert!(!from.exists(), "the source must be gone");
}

/// A child file holding other content than the file the destination holds under its name fails
/// the merge, and both keep what they hold.
#[tokio::test]
async fn rename_merging_a_directory_refuses_a_file_the_destination_holds_otherwise() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir(&from).expect("create source");
    std::fs::create_dir(&to).expect("create destination");
    for (directory, content) in [(&from, &b"incoming"[..]), (&to, b"held")] {
        std::fs::write(directory.join("taken"), content).expect("write child");
    }
    std::fs::write(from.join("longer"), b"incoming, and longer").expect("write child");
    std::fs::write(to.join("longer"), b"held").expect("write held child");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect_err("a file of other content must not be replaced");

    assert_eq!(Some(b"held".to_vec()), std::fs::read(to.join("taken")).ok());
    assert_eq!(
        Some(b"held".to_vec()),
        std::fs::read(to.join("longer")).ok()
    );
    let left: Vec<Option<Vec<u8>>> = ["taken", "longer"]
        .iter()
        .map(|name| std::fs::read(from.join(name)).ok())
        .collect();
    assert_eq!(
        vec![
            Some(b"incoming".to_vec()),
            Some(b"incoming, and longer".to_vec())
        ],
        left,
        "the source keeps the files that were refused or not reached"
    );
}

/// A merge of two directories that meets a file of other content moves no child:
/// the children the destination holds nothing under stay in the source with the rest, and the
/// destination keeps only what it held.
#[tokio::test]
async fn a_refused_merge_of_a_directory_moves_no_child() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir_all(&from).expect("create source");
    std::fs::create_dir_all(&to).expect("create destination");
    let free: Vec<String> = (0..16).map(|index| format!("free{index}")).collect();
    for name in &free {
        std::fs::write(from.join(name), name).expect("write a free child");
    }
    std::fs::write(from.join("clash"), b"incoming").expect("write the clashing child");
    std::fs::write(to.join("clash"), b"held").expect("write the held child");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect_err("a file of other content must not be replaced");

    for name in &free {
        assert_eq!(
            Some(name.as_bytes().to_vec()),
            std::fs::read(from.join(name)).ok(),
            "{name} stays in the source"
        );
        assert!(!to.join(name).exists(), "{name} is not moved");
    }
    assert_eq!(
        Some(b"incoming".to_vec()),
        std::fs::read(from.join("clash")).ok()
    );
    assert_eq!(Some(b"held".to_vec()), std::fs::read(to.join("clash")).ok());
}

/// A replacing rename of a directory onto a directory merges the two: a child file replaces a
/// file of other content at its destination, at any depth, the destination keeps the files the
/// source holds nothing under, and the source is gone.
#[tokio::test]
async fn a_replacing_rename_merges_replacing_files_of_other_content() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir_all(from.join("sub")).expect("create source");
    std::fs::create_dir_all(to.join("sub")).expect("create destination");
    for (path, content) in [
        (from.join("taken"), &b"incoming"[..]),
        (from.join("free"), b"free"),
        (from.join("alike"), b"alike"),
        (from.join("sub/deep"), b"incoming deep"),
        (to.join("taken"), b"held"),
        (to.join("kept"), b"kept"),
        (to.join("alike"), b"alike"),
        (to.join("sub/deep"), b"held deep"),
    ] {
        std::fs::write(path, content).expect("write a child");
    }
    let operation = os_operation(dir.path()).await;

    operation
        .rename_replacing(&relative("from"), &relative("to"))
        .await
        .expect("the merge replaces the files of other content");

    for (name, content) in [
        ("taken", &b"incoming"[..]),
        ("free", b"free"),
        ("alike", b"alike"),
        ("kept", b"kept"),
        ("sub/deep", b"incoming deep"),
    ] {
        assert_eq!(
            Some(content.to_vec()),
            std::fs::read(to.join(name)).ok(),
            "{name}"
        );
    }
    assert!(!from.exists(), "the source is gone");
}

/// A replacing rename of a file onto a file of other content replaces it and leaves no source.
#[tokio::test]
async fn a_replacing_rename_of_a_file_replaces_the_file_of_other_content() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("from"), b"incoming").expect("write the source");
    std::fs::write(dir.path().join("to"), b"held").expect("write the destination");
    let operation = os_operation(dir.path()).await;

    operation
        .rename_replacing(&relative("from"), &relative("to"))
        .await
        .expect("the file replaces the one of other content");

    assert_eq!(
        Some(b"incoming".to_vec()),
        std::fs::read(dir.path().join("to")).ok()
    );
    assert!(!dir.path().join("from").exists(), "the source is gone");
}

/// A replacing rename of a directory whose child file meets a directory at its destination is
/// refused, as a file and a directory cannot be merged, and moves no child.
#[tokio::test]
async fn a_replacing_rename_refuses_a_file_against_a_directory_and_moves_nothing() {
    let dir = temp_dir();
    let from = dir.path().join("from");
    let to = dir.path().join("to");
    std::fs::create_dir_all(&from).expect("create source");
    std::fs::create_dir_all(to.join("clash")).expect("create destination");
    let free: Vec<String> = (0..16).map(|index| format!("free{index}")).collect();
    for name in &free {
        std::fs::write(from.join(name), name).expect("write a free child");
    }
    std::fs::write(from.join("clash"), b"file").expect("write the clashing file");
    let operation = os_operation(dir.path()).await;

    operation
        .rename_replacing(&relative("from"), &relative("to"))
        .await
        .expect_err("a file and a directory are not merged");

    for name in &free {
        assert!(from.join(name).exists(), "{name} stays in the source");
        assert!(!to.join(name).exists(), "{name} is not moved");
    }
    assert!(from.join("clash").is_file());
    assert!(to.join("clash").is_dir());
}

/// The check of a rename onto a directory answers the path below the destination of each file of
/// other content the merge would meet, at any depth, and nothing where every file it meets holds
/// the same content or the destination holds nothing; it answers local modifications for an entry
/// of another kind, and moves nothing.
#[tokio::test]
async fn the_check_of_a_respelling_answers_what_the_merge_would_replace() {
    for (held_deep, clashes) in [
        (Some(&b"other"[..]), vec![relative("to/sub/deep")]),
        (Some(b"incoming"), Vec::new()),
        (None, Vec::new()),
    ] {
        let dir = temp_dir();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("sub")).expect("create source");
        std::fs::create_dir_all(to.join("sub")).expect("create destination");
        std::fs::write(from.join("free"), b"free").expect("write a free child");
        std::fs::write(from.join("sub/deep"), b"incoming").expect("write the deep child");
        if let Some(held) = held_deep {
            std::fs::write(to.join("sub/deep"), held).expect("write the held deep child");
        }
        let operation = os_operation(dir.path()).await;

        let checked = operation
            .check_respelling(&relative("from"), &relative("to"))
            .await
            .expect("the check answers the clashes");

        assert_eq!(clashes, checked, "{held_deep:?}");
        assert!(from.join("free").exists(), "{held_deep:?}");
        assert!(!to.join("free").exists(), "{held_deep:?}");
    }

    let dir = temp_dir();
    std::fs::create_dir_all(dir.path().join("from")).expect("create source");
    std::fs::create_dir_all(dir.path().join("to/clash")).expect("create destination");
    std::fs::write(dir.path().join("from/clash"), b"file").expect("write the clashing file");
    let operation = os_operation(dir.path()).await;
    assert!(
        operation
            .check_respelling(&relative("from"), &relative("to"))
            .await
            .is_err_and(|err| err.is_local_modifications()),
        "a file against a directory"
    );
}

/// A merge of two directories follows no symbolic link: a link against the file it names, against
/// a directory, or against a link of other target text, dangling or not, fails the merge and moves
/// no child; a link against a link of the same target text is dropped and the rest merged. A
/// replacing merge replaces a link of other target text but still refuses a link against a file or
/// a directory.
#[cfg(unix)]
#[tokio::test]
async fn a_merge_of_a_directory_follows_no_link() {
    enum Held {
        File,
        Directory,
        Link(&'static str),
    }
    for (incoming, held, replacing, merged) in [
        ("../to/clash", Held::File, false, false),
        ("../to/clash", Held::File, true, false),
        ("../elsewhere", Held::Directory, false, false),
        ("../gone", Held::Link("../absent"), false, false),
        ("../gone", Held::Link("../absent"), true, true),
        ("../gone", Held::Link("../gone"), false, true),
    ] {
        let dir = temp_dir();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(&from).expect("create source");
        std::fs::create_dir_all(&to).expect("create destination");
        let free: Vec<String> = (0..16).map(|index| format!("free{index}")).collect();
        for name in &free {
            std::fs::write(from.join(name), name).expect("write a free child");
        }
        std::os::unix::fs::symlink(incoming, from.join("clash")).expect("create the link");
        match held {
            Held::File => std::fs::write(to.join("clash"), b"held").expect("write the file"),
            Held::Directory => std::fs::create_dir(to.join("clash")).expect("create directory"),
            Held::Link(target) => {
                std::os::unix::fs::symlink(target, to.join("clash")).expect("create the link");
            }
        }
        let held_before = std::fs::symlink_metadata(to.join("clash")).expect("held");
        let operation = os_operation(dir.path()).await;

        let renamed = if replacing {
            operation
                .rename_replacing(&relative("from"), &relative("to"))
                .await
        } else {
            operation.rename(&relative("from"), &relative("to")).await
        };

        let label = format!("{incoming}, replacing {replacing}");
        assert_eq!(merged, renamed.is_ok(), "{label}: {renamed:?}");
        if merged {
            assert!(!from.exists(), "{label}: the source is gone");
            assert_eq!(
                std::path::PathBuf::from(incoming),
                std::fs::read_link(to.join("clash")).expect("the link"),
                "{label}"
            );
            continue;
        }
        for name in &free {
            assert!(
                from.join(name).exists(),
                "{label}: {name} stays in the source"
            );
            assert!(!to.join(name).exists(), "{label}: {name} is not moved");
        }
        assert_eq!(
            std::path::PathBuf::from(incoming),
            std::fs::read_link(from.join("clash")).expect("the source's link"),
            "{label}"
        );
        let held_after = std::fs::symlink_metadata(to.join("clash")).expect("held");
        assert_eq!(
            (held_before.file_type(), held_before.len()),
            (held_after.file_type(), held_after.len()),
            "{label}: the destination's entry stays"
        );
    }
}

/// A stage's rename to another spelling merging two directories, the destination holding entries
/// of its own, either of which holds an entry whose name is not text, is refused for an invalid
/// path naming the entry before it moves anything, and so is its dry run. A plain rename and its
/// check, which a sync takes, merge the two as they merge any others, the name moving with them.
#[tokio::test]
async fn a_respelling_of_a_directory_holding_a_name_that_is_not_text_moves_nothing() {
    for in_source in [true, false] {
        let dir = temp_dir();
        if case_insensitive(dir.path()) {
            return;
        }
        let from = dir.path().join("dir");
        let to = dir.path().join("Dir");
        std::fs::create_dir_all(&from).expect("create source");
        std::fs::create_dir_all(&to).expect("create destination");
        let free: Vec<String> = (0..16).map(|index| format!("free{index}")).collect();
        for name in &free {
            std::fs::write(from.join(name), name).expect("write a free child");
        }
        std::fs::write(to.join("held"), b"held").expect("write a held child");
        let holder = if in_source { &from } else { &to };
        if std::fs::write(holder.join(name_that_is_not_text()), b"bytes").is_err() {
            return;
        }
        let operation = os_operation(dir.path()).await;

        let dry_run = crate::fs::filesystem_provider::test_execution_with(
            lore_revision::interface::LoreGlobalArgs {
                dry_run: 1,
                ..Default::default()
            },
        );
        let dry = LORE_CONTEXT.scope(dry_run, os_operation(dir.path())).await;
        let names_the_entry = |refused: Result<(), FsError>| {
            matches!(
                refused,
                Err(FsError::InvalidPath(invalid))
                    if invalid.path == name_that_is_not_text().to_string_lossy()
            )
        };
        assert!(
            names_the_entry(
                dry.rename_to_spelling(&relative("dir"), &relative("Dir"))
                    .await
            ),
            "in source {in_source}: the dry run"
        );
        assert!(
            names_the_entry(
                operation
                    .rename_to_spelling(&relative("dir"), &relative("Dir"))
                    .await
            ),
            "in source {in_source}: the rename"
        );
        for name in &free {
            assert!(
                from.join(name).exists(),
                "in source {in_source}: {name} stays"
            );
            assert!(
                !to.join(name).exists(),
                "in source {in_source}: {name} is not moved"
            );
        }

        assert_eq!(
            operation
                .check_respelling(&relative("dir"), &relative("Dir"))
                .await
                .expect("the check of a plain rename passes"),
            Vec::<RelativePath>::new(),
            "in source {in_source}: the check"
        );
        operation
            .rename(&relative("dir"), &relative("Dir"))
            .await
            .expect("a plain rename merges the two");
        assert!(!from.exists(), "in source {in_source}: the source goes");
        for name in &free {
            assert!(
                to.join(name).exists(),
                "in source {in_source}: {name} moves"
            );
        }
        assert!(
            to.join(name_that_is_not_text()).exists(),
            "in source {in_source}: the name that is not text is kept"
        );
    }
}

/// On Windows, where a symbolic link or junction is described as the file or directory it is made
/// to, a merge of a directory still follows none: a junction against a directory, and a symbolic
/// link to a file against that file, are refused, plain or replacing, before any child moves, and
/// the directory the junction leads to keeps its files. The symbolic link needs a privilege Windows
/// may not grant, and its half is passed over where none can be created; a junction needs none.
#[cfg(windows)]
#[tokio::test]
async fn a_merge_of_a_directory_follows_no_reparse_point() {
    for (file_link, replacing) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = temp_dir();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&from).expect("create source");
        std::fs::create_dir_all(&to).expect("create destination");
        std::fs::create_dir_all(&elsewhere).expect("create the junction's target");
        std::fs::write(elsewhere.join("inside"), b"inside").expect("write the target's file");
        let free: Vec<String> = (0..16).map(|index| format!("free{index}")).collect();
        for name in &free {
            std::fs::write(from.join(name), name).expect("write a free child");
        }
        if file_link {
            std::fs::write(to.join("clash"), b"held").expect("write the file");
            if std::os::windows::fs::symlink_file(to.join("clash"), from.join("clash")).is_err() {
                eprintln!("skipping the symbolic link: this machine creates none");
                continue;
            }
        } else {
            std::fs::create_dir_all(to.join("clash")).expect("create the directory");
            std::fs::write(to.join("clash/held"), b"held").expect("write the held file");
            lore_io::junction::create_junction(&elsewhere, &from.join("clash"))
                .expect("create the junction");
        }
        let operation = os_operation(dir.path()).await;

        let renamed = if replacing {
            operation
                .rename_replacing(&relative("from"), &relative("to"))
                .await
        } else {
            operation.rename(&relative("from"), &relative("to")).await
        };

        let label = format!("file link {file_link}, replacing {replacing}");
        assert!(renamed.is_err(), "{label}: {renamed:?}");
        for name in &free {
            assert!(
                from.join(name).exists(),
                "{label}: {name} stays in the source"
            );
            assert!(!to.join(name).exists(), "{label}: {name} is not moved");
        }
        assert!(
            std::fs::read_link(from.join("clash")).is_ok(),
            "{label}: the source's link stays"
        );
        assert_eq!(
            Some(b"inside".to_vec()),
            std::fs::read(elsewhere.join("inside")).ok(),
            "{label}: the junction's target keeps its file"
        );
        let held = if file_link {
            to.join("clash")
        } else {
            to.join("clash/held")
        };
        assert_eq!(Some(b"held".to_vec()), std::fs::read(held).ok(), "{label}");
    }
}

/// A file moved to another spelling of its name, where the file system holds a file under each,
/// replaces nothing: the source is dropped where the two hold the same content, and the move
/// fails, both kept, where they hold other content. Only a file system that tells case apart
/// holds the two.
#[tokio::test]
async fn rename_to_another_spelling_replaces_no_file() {
    for (incoming, landed) in [(&b"held"[..], true), (b"other", false)] {
        let dir = temp_dir();
        if case_insensitive(dir.path()) {
            return;
        }
        std::fs::write(dir.path().join("Orange.txt"), b"held").expect("write destination");
        std::fs::write(dir.path().join("orange.txt"), incoming).expect("write source");
        let operation = os_operation(dir.path()).await;

        let moved = operation
            .rename(&relative("orange.txt"), &relative("Orange.txt"))
            .await;

        assert_eq!(landed, moved.is_ok(), "content alike: {landed}");
        assert_eq!(
            Some(b"held".to_vec()),
            std::fs::read(dir.path().join("Orange.txt")).ok(),
            "the destination keeps its own, content alike: {landed}"
        );
        assert_eq!(
            (!landed).then(|| incoming.to_vec()),
            std::fs::read(dir.path().join("orange.txt")).ok(),
            "the source is dropped only where alike: {landed}"
        );
    }
}

/// A dry run renaming a path to another spelling of its name moves nothing, and the operation
/// then reads the new spelling from where the content stays: a path below a respelled directory,
/// a directory below it respelled in turn, and the listing of a directory held under both
/// spellings, which lists the children of both. A file the rename would replace with other
/// content fails the dry run. Only a file system that tells case apart holds the spellings
/// apart.
#[tokio::test]
async fn rename_to_spelling_in_a_dry_run_moves_nothing_and_reads_as_moved() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let root = dir.path();
    for held in ["dir/Sub", "Both/Deep", "both/Deep", "Apart", "apart"] {
        std::fs::create_dir_all(root.join(held)).expect("create directory");
    }
    for (file, content) in [
        ("dir/Sub/x", "x"),
        ("Both/a", "a"),
        ("both/b", "b"),
        ("both/Deep/c", "c"),
        ("Apart/same", "one"),
        ("apart/same", "other"),
    ] {
        std::fs::write(root.join(file), content).expect("write file");
    }
    let dry_run = crate::fs::filesystem_provider::test_execution_with(
        lore_revision::interface::LoreGlobalArgs {
            dry_run: 1,
            ..Default::default()
        },
    );
    let operation = LORE_CONTEXT.scope(dry_run, os_operation(root)).await;

    // The renames a stage unifying spellings asks for, outermost first.
    for (from, to) in [("dir", "Dir"), ("Dir/Sub", "Dir/sub"), ("both", "Both")] {
        operation
            .rename_to_spelling(&relative(from), &relative(to))
            .await
            .expect("a dry run of a rename that replaces nothing");
    }
    operation
        .rename_to_spelling(&relative("apart"), &relative("Apart"))
        .await
        .expect_err("the rename would replace a file holding other content");

    // Every new spelling reads what the rename would have left there.
    for moved in ["Dir/sub/x", "Both/a", "Both/b", "Both/Deep/c"] {
        let info = operation.file_info(&relative(moved)).await.expect("stat");
        assert!(info.is_file(), "{moved} reads as moved");
    }
    let mut listing = operation
        .read_directory(&relative("Both"))
        .await
        .expect("list the directory held under both spellings");
    let mut listed = Vec::new();
    while let Some(entry) = listing.next().await {
        listed.push(entry.expect("entry").name);
    }
    listed.sort();
    assert_eq!(listed, ["Deep", "a", "b"]);

    // Nothing moved on the file system.
    for held in ["dir/Sub/x", "both/b", "both/Deep/c", "apart/same"] {
        assert!(root.join(held).exists(), "{held} stays where it was");
    }
    for absent in ["Dir", "Both/b", "Both/Deep/c"] {
        assert!(!root.join(absent).exists(), "{absent} was not created");
    }
}

/// A dry run of two renames to another spelling in a row, the second merging a directory the
/// first answered for into another spelling, reads a file the first left below it where the
/// file system holds it: `a` into `A`, which leaves `a/b/y` at `A/b/y`, then `A/b` into `A/B`,
/// which reads it at `A/B/y` and lists it there, alongside the files `A/b` and `A/B` hold
/// themselves. Nothing moves. Only a file system that tells case apart holds the spellings apart.
#[tokio::test]
async fn rename_to_spelling_in_a_dry_run_follows_a_move_it_answered_before() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let root = dir.path();
    for (file, content) in [("A/B/x", "x"), ("a/b/y", "y"), ("A/b/z", "z")] {
        std::fs::create_dir_all(root.join(file).parent().expect("a parent"))
            .expect("create directory");
        std::fs::write(root.join(file), content).expect("write file");
    }
    let dry_run = crate::fs::filesystem_provider::test_execution_with(
        lore_revision::interface::LoreGlobalArgs {
            dry_run: 1,
            ..Default::default()
        },
    );
    let operation = LORE_CONTEXT.scope(dry_run, os_operation(root)).await;

    for (from, to) in [("a", "A"), ("A/b", "A/B")] {
        operation
            .rename_to_spelling(&relative(from), &relative(to))
            .await
            .expect("a dry run of a rename that replaces nothing");
    }

    for moved in ["A/B/x", "A/B/y", "A/B/z"] {
        let info = operation.file_info(&relative(moved)).await.expect("stat");
        assert!(info.is_file(), "{moved} reads as moved");
    }
    let mut listing = operation
        .read_directory(&relative("A/B"))
        .await
        .expect("list the merged directory");
    let mut listed = Vec::new();
    while let Some(entry) = listing.next().await {
        listed.push(entry.expect("entry").name);
    }
    listed.sort();
    assert_eq!(listed, ["x", "y", "z"]);
    for held in ["A/B/x", "a/b/y", "A/b/z"] {
        assert!(root.join(held).exists(), "{held} stays where it was");
    }
    assert!(!root.join("A/B/y").exists(), "A/B/y was not created");
}

/// A dry run's rename of a directory into another spelling it answers for without moving it lists
/// the directory with the files it would have moved there, and passes over each symbolic link it
/// would have moved, as a listing passes over one on disk: a link to a directory, to a file, and
/// one that names nothing. Only a file system that tells case apart holds the spellings apart.
#[cfg(unix)]
#[tokio::test]
async fn rename_to_spelling_in_a_dry_run_lists_no_symbolic_link_it_answered_for() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let root = dir.path();
    let outside = temp_dir();
    std::fs::create_dir(outside.path().join("dir")).expect("create the outside directory");
    std::fs::write(outside.path().join("dir/inside"), b"inside").expect("write file");
    std::fs::write(outside.path().join("file"), b"file").expect("write file");
    std::fs::create_dir_all(root.join("A")).expect("create directory");
    std::fs::create_dir_all(root.join("a")).expect("create directory");
    std::fs::write(root.join("A/x"), b"x").expect("write file");
    std::fs::write(root.join("a/y"), b"y").expect("write file");
    for (link, target) in [
        ("a/to_dir", outside.path().join("dir")),
        ("a/to_file", outside.path().join("file")),
        ("a/dangling", outside.path().join("nothing")),
    ] {
        std::os::unix::fs::symlink(target, root.join(link)).expect("create the link");
    }
    let dry_run = crate::fs::filesystem_provider::test_execution_with(
        lore_revision::interface::LoreGlobalArgs {
            dry_run: 1,
            ..Default::default()
        },
    );
    let operation = LORE_CONTEXT.scope(dry_run, os_operation(root)).await;

    operation
        .rename_to_spelling(&relative("a"), &relative("A"))
        .await
        .expect("a dry run of a rename that replaces nothing");

    let mut listing = operation
        .read_directory(&relative("A"))
        .await
        .expect("list the merged directory");
    let mut listed = Vec::new();
    while let Some(entry) = listing.next().await {
        listed.push(entry.expect("entry").name);
    }
    listed.sort();
    assert_eq!(listed, ["x", "y"]);
}

/// A rename into a directory the file system lacks is refused for a directory as for a file: the
/// source keeps what it holds, and nothing is created at the destination.
#[tokio::test]
async fn rename_refuses_a_destination_whose_directory_is_missing() {
    let dir = temp_dir();
    std::fs::create_dir(dir.path().join("from")).expect("create source");
    std::fs::write(dir.path().join("from").join("child"), b"kept").expect("write child");
    std::fs::write(dir.path().join("file"), b"kept").expect("write file");
    let operation = os_operation(dir.path()).await;

    for source in ["from", "file"] {
        operation
            .rename(&relative(source), &relative(&format!("missing/{source}")))
            .await
            .expect_err("the destination's directory is missing");
    }

    assert!(!dir.path().join("missing").exists());
    assert_eq!(
        Some(b"kept".to_vec()),
        std::fs::read(dir.path().join("from").join("child")).ok()
    );
    assert_eq!(
        Some(b"kept".to_vec()),
        std::fs::read(dir.path().join("file")).ok()
    );
}

/// A file and a directory are not two spellings of one thing, so there is no move that leaves
/// one of them.
#[tokio::test]
async fn rename_refuses_a_destination_of_another_kind() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("from"), b"").expect("write source");
    std::fs::create_dir(dir.path().join("to")).expect("create destination");
    let operation = os_operation(dir.path()).await;

    operation
        .rename(&relative("from"), &relative("to"))
        .await
        .expect_err("a file must not land on a directory");

    assert!(dir.path().join("from").is_file(), "the source must survive");
    assert!(
        dir.path().join("to").is_dir(),
        "the destination must survive"
    );
}

/// A second path to `name` in `dir` naming the same entry: the name in another case where the file
/// system folds case, and the name through `.` where it does not.
fn same_entry(dir: &Path, name: &str) -> PathBuf {
    if case_insensitive(dir) {
        dir.join(name.to_uppercase())
    } else {
        dir.join(".").join(name)
    }
}

/// Two paths name one entry only where they lead to the same file, symbolic links followed: a
/// link to it does, another spelling does where the file system folds case, and another file and a
/// path naming nothing never do. A first path naming nothing, one through a file included, is
/// answered as naming nothing.
#[tokio::test]
async fn names_one_entry_only_for_paths_to_the_same_file() {
    let dir = temp_dir();
    std::fs::write(dir.path().join("file"), b"").expect("write the file");
    std::fs::write(dir.path().join("other"), b"").expect("write the other file");
    let folds_case = case_insensitive(dir.path());
    #[cfg(target_family = "unix")]
    let linked = std::os::unix::fs::symlink("file", dir.path().join("link")).is_ok();
    #[cfg(target_family = "windows")]
    let linked = std::os::windows::fs::symlink_file("file", dir.path().join("link")).is_ok();
    let operation = os_operation(dir.path()).await;

    let mut cases = vec![
        ("file", "file", Some(true)),
        ("file", "FILE", Some(folds_case)),
        ("file", "other", Some(false)),
        ("file", "missing", Some(false)),
        ("file", "other/child", Some(false)),
        ("missing", "file", None),
        ("other/child", "file", None),
    ];
    if linked {
        cases.push(("file", "link", Some(true)));
    }
    for (from, to, one) in cases {
        assert_eq!(
            operation
                .names_one_entry(&relative(from), &relative(to))
                .await
                .expect("an answer"),
            one,
            "{from} and {to}"
        );
    }
}

/// A rename holds no unification, which it boxes only where the rename is refused: its future is
/// smaller than the unification's, which would otherwise make every rename as large.
#[test]
fn a_rename_holds_no_unification() {
    let (from, to) = (Path::new("from"), Path::new("to"));
    let rename = rename_unifying(from, to, HeldFiles::Kept);
    let unification =
        unify_refused_rename(from, to, std::io::ErrorKind::Other.into(), HeldFiles::Kept);
    assert!(
        size_of_val(&rename) < size_of_val(&unification),
        "the rename holds {} bytes, the unification {}",
        size_of_val(&rename),
        size_of_val(&unification)
    );
}

/// A refused rename of a file to a path naming its own entry, as a case-only rename does on a file
/// system that folds case, removes nothing: the refusal is answered and the file keeps what it
/// holds.
#[tokio::test]
async fn a_refused_rename_of_a_file_to_its_own_entry_keeps_it() {
    let dir = temp_dir();
    let file = dir.path().join("file");
    std::fs::write(&file, b"kept").expect("write the file");

    let refused = unify_refused_rename(
        &file,
        &same_entry(dir.path(), "file"),
        std::io::ErrorKind::PermissionDenied.into(),
        HeldFiles::Kept,
    )
    .await
    .expect_err("an entry is not unified with itself");

    assert_eq!(std::io::ErrorKind::PermissionDenied, refused.kind());
    assert_eq!(Some(b"kept".to_vec()), std::fs::read(&file).ok());
}

/// A refused rename of a directory to a path naming its own entry does not enter it as its own
/// destination: the refusal is answered and the directory keeps its children.
#[tokio::test]
async fn a_refused_rename_of_a_directory_to_its_own_entry_keeps_it() {
    let dir = temp_dir();
    let directory = dir.path().join("directory");
    std::fs::create_dir(&directory).expect("create the directory");
    std::fs::write(directory.join("entry"), b"kept").expect("write the entry");

    let refused = unify_refused_rename(
        &directory,
        &same_entry(dir.path(), "directory"),
        std::io::ErrorKind::PermissionDenied.into(),
        HeldFiles::Kept,
    )
    .await
    .expect_err("an entry is not unified with itself");

    assert_eq!(std::io::ErrorKind::PermissionDenied, refused.kind());
    assert_eq!(
        Some(b"kept".to_vec()),
        std::fs::read(directory.join("entry")).ok()
    );
}

/// The jobs this thread queues on the syscall pool while `future` runs, of every kind and
/// priority, and what `future` answers.
async fn jobs_queued_while<T>(future: impl Future<Output = T>) -> (u64, T) {
    let before = lore_io::pool::queued_on_this_thread();
    let output = future.await;
    let queued = lore_io::pool::queued_on_this_thread().since(before);
    (queued.reads.iter().chain(&queued.writes).sum(), output)
}

/// The duplicate check of a move reads both names, and whether they are one entry, in one job on
/// the syscall pool: for a destination naming nothing, a source naming nothing, two directories,
/// two files the move replaces, which are answered without their content being compared, and two
/// names of one entry, two hard links of a file or a symbolic link and itself, which are answered
/// as one entry without their content or link targets being compared.
#[tokio::test]
async fn a_duplicate_check_reads_both_names_in_one_job() {
    let dir = temp_dir();
    for name in ["from_dir", "to_dir"] {
        std::fs::create_dir(dir.path().join(name)).expect("create a directory");
    }
    for name in ["from_file", "to_file"] {
        std::fs::write(dir.path().join(name), name).expect("write a file");
    }
    let path = |name: &str| dir.path().join(name);
    std::fs::hard_link(path("from_file"), path("hard")).expect("link the file");
    #[cfg(target_family = "unix")]
    let linked = std::os::unix::fs::symlink("to_file", path("link")).is_ok();
    #[cfg(target_family = "windows")]
    let linked = std::os::windows::fs::symlink_file("to_file", path("link")).is_ok();

    let mut cases = vec![
        (
            "from_file",
            "absent",
            HeldFiles::Kept,
            HeldDuplicate::Nothing,
        ),
        (
            "absent",
            "to_file",
            HeldFiles::Kept,
            HeldDuplicate::OneEntry,
        ),
        (
            "from_dir",
            "to_dir",
            HeldFiles::Kept,
            HeldDuplicate::Directories,
        ),
        (
            "from_file",
            "to_file",
            HeldFiles::Replaced,
            HeldDuplicate::Files,
        ),
        (
            "from_file",
            "hard",
            HeldFiles::Kept,
            HeldDuplicate::OneEntry,
        ),
    ];
    if linked {
        cases.push(("link", "link", HeldFiles::Kept, HeldDuplicate::OneEntry));
    }
    for (from, to, held, answer) in cases {
        let (jobs, held) = jobs_queued_while(held_duplicate(&path(from), &path(to), held)).await;
        assert_eq!(held.expect("an answer"), answer, "{from} onto {to}");
        assert_eq!(jobs, 1, "{from} onto {to}");
    }
}

/// The content each fragment of a list [`stored_node`] stores holds, in bytes.
const LEAF_LEN: usize = 16 * 1024;

/// A file node holding `content`, stored as one fragment or, where `listed` asks for it, as a
/// list of fragments, and carrying the executable bit where `executable` asks for it.
///
/// The two shapes reach the file differently: one fragment is written whole and its write
/// captures the file's metadata, and a list streams into the file and captures none.
async fn stored_node(
    repository: &Arc<RepositoryContext>,
    content: &[u8],
    listed: bool,
    executable: bool,
) -> Node {
    let mut node = if listed {
        stored_as_list(repository, content, LEAF_LEN).await
    } else {
        let mut node = file_node(content);
        node.address = store_fragment(
            repository,
            content,
            FragmentFlags::empty(),
            content.len() as u64,
        )
        .await;
        node
    };
    if executable {
        node.mode = NodeFileMode::Executable.bits();
    }
    node
}

/// A written node answers what a stat of the file it left reads, whichever shape the content
/// is stored in, and on Unix the file carries the executable bit the node does.
#[tokio::test]
async fn a_written_node_answers_what_the_file_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            let repository = working_tree_repository(dir.path()).await;
            let operation = repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation over the working tree");
            let content: Vec<u8> = (0..40 * 1024).map(|index| (index % 251) as u8).collect();

            for (name, listed, executable) in [
                ("whole", false, false),
                ("whole.sh", false, true),
                ("listed", true, false),
                ("listed.sh", true, true),
            ] {
                let node = stored_node(&repository, &content, listed, executable).await;
                let info = operation
                    .write_node(repository.clone(), &node, &relative(name))
                    .await
                    .expect("writing the node");

                let path = dir.path().join(name);
                assert_eq!(
                    content,
                    std::fs::read(&path).expect("read the file"),
                    "{name} holds the node's content"
                );
                assert_eq!(
                    FileInfo::from_metadata(&std::fs::metadata(&path).expect("stat the file")),
                    info,
                    "{name} answers what a stat reads"
                );
                if cfg!(unix) {
                    assert_eq!(
                        Some(executable),
                        info.executable(),
                        "{name} carries the node's executable bit"
                    );
                }
            }
        })
        .await;
}

/// On Windows, on a volume that keeps the time a write answers, NTFS or `ReFS`, a node of one
/// fragment answers what its write answered, which is what a stat of the closed file reads, and
/// queues one job fewer than on a volume not measured, where the file is stat'd once written:
/// written through the file cache or past it, with its time read on the handle or set there.
/// Elsewhere the file is stat'd whatever the volume. A node written from a fragment list answers
/// what a stat reads. The content's length is not a multiple of the unbuffered alignment, so a
/// write past the file cache sets the file's end after the write, and each case writes a hundred
/// files, so that a time the file system moved as a file closed shows in one of them.
#[tokio::test]
async fn a_whole_node_on_a_measured_windows_volume_answers_its_write_without_a_stat() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let dir = temp_dir();
        #[cfg(target_family = "windows")]
        let measured = lore_revision::repository::volume_written_time(dir.path()).await;
        #[cfg(not(target_family = "windows"))]
        let measured = WrittenTime::KeptAtWrite;
        if measured == WrittenTime::Unmeasured {
            eprintln!("the temporary directory is on neither NTFS nor ReFS");
            return;
        }
        let repository = working_tree_repository(dir.path()).await;
        let operation = repository
            .file_system()
            .begin_operation()
            .await
            .expect("beginning an operation over the working tree");
        let content: Vec<u8> = (0..40 * 1024 + 1)
            .map(|index| (index % 251) as u8)
            .collect();
        let whole = stored_node(&repository, &content, false, false).await;
        let listed = stored_node(&repository, &content, true, false).await;
        operation
            .write_node(repository.clone(), &whole, &relative("warm"))
            .await
            .expect("writing the node");

        let mut unmeasured = Vec::new();
        let mut trusted = Vec::new();
        for (case, node, written_time, direct) in [
            ("unmeasured", &whole, WrittenTime::Unmeasured, false),
            ("measured", &whole, measured, false),
            ("measured-direct", &whole, measured, true),
            ("stamped", &whole, WrittenTime::SettledAtClose, false),
            ("stamped-direct", &whole, WrittenTime::SettledAtClose, true),
            ("unmeasured-again", &whole, WrittenTime::Unmeasured, false),
            ("listed", &listed, measured, false),
        ] {
            repository.set_written_time(written_time);
            repository.set_direct_file_write(direct);
            for index in 0..100 {
                let name = format!("{case}-{index}");
                let at = relative(&name);
                let write = operation.write_node(repository.clone(), node, &at);
                let (jobs, info) = jobs_queued_while(write).await;
                let info = info.expect("writing the node");
                let path = dir.path().join(&name);
                assert_eq!(
                    FileInfo::from_metadata(&std::fs::metadata(&path).expect("stat the file")),
                    info,
                    "{name} answers what a stat reads"
                );
                assert_eq!(
                    content,
                    std::fs::read(&path).expect("read the file"),
                    "{name} holds the node's content"
                );
                if std::ptr::eq(node, &listed) {
                    continue;
                }
                if written_time == WrittenTime::Unmeasured {
                    unmeasured.push(jobs);
                } else {
                    trusted.push((name, jobs));
                }
            }
        }

        assert!(
            unmeasured.iter().all(|jobs| *jobs == unmeasured[0]),
            "a write queues as many jobs each time: {unmeasured:?}"
        );
        let stats_left_out = u64::from(cfg!(target_family = "windows"));
        for (name, jobs) in trusted {
            assert_eq!(
                jobs + stats_left_out,
                unmeasured[0],
                "{name} is stat'd once written only off Windows"
            );
        }
    }))
    .await;
}

/// A node written below directories that are not there creates them, one level or several
/// deep, whichever shape the content is stored in, and a node written into a directory that is
/// there lands beside what it holds.
#[tokio::test]
async fn a_node_written_below_missing_directories_creates_them() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            let repository = working_tree_repository(dir.path()).await;
            let operation = repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation over the working tree");
            let content: Vec<u8> = (0..40 * 1024).map(|index| (index % 251) as u8).collect();

            for (name, listed) in [
                ("whole/file", false),
                ("listed/file", true),
                ("whole/deeper/below/file", false),
                ("listed/deeper/below/file", true),
                ("whole/beside", false),
                ("listed/beside", true),
            ] {
                let node = stored_node(&repository, &content, listed, false).await;
                let info = operation
                    .write_node(repository.clone(), &node, &relative(name))
                    .await
                    .unwrap_or_else(|err| panic!("writing {name}: {err}"));

                let path = dir.path().join(name);
                assert_eq!(
                    content,
                    std::fs::read(&path).expect("read the file"),
                    "{name} holds the node's content"
                );
                assert_eq!(
                    FileInfo::from_metadata(&std::fs::metadata(&path).expect("stat the file")),
                    info,
                    "{name} answers what a stat reads"
                );
            }
            for directory in ["whole", "listed"] {
                let mut names: Vec<_> = std::fs::read_dir(dir.path().join(directory))
                    .expect("list the directory")
                    .map(|entry| entry.expect("an entry").file_name())
                    .collect();
                names.sort();
                assert_eq!(
                    names,
                    ["beside", "deeper", "file"],
                    "{directory} holds what was written and nothing else"
                );
            }
        })
        .await;
}

/// A node written where a file stands in for the directory above it fails at once, and leaves
/// that file as it was.
#[tokio::test]
async fn a_node_written_below_a_file_fails() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            let repository = working_tree_repository(dir.path()).await;
            let operation = repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation over the working tree");
            let blocker = dir.path().join("blocker");
            std::fs::write(&blocker, b"kept").expect("write the blocking file");
            let content: Vec<u8> = (0..40 * 1024).map(|index| (index % 251) as u8).collect();

            for listed in [false, true] {
                let node = stored_node(&repository, &content, listed, false).await;
                let path = relative("blocker/file");
                let write = operation.write_node(repository.clone(), &node, &path);
                let result = tokio::time::timeout(std::time::Duration::from_secs(5), write)
                    .await
                    .expect("the write fails without waiting out the retries");

                assert!(result.is_err(), "a node cannot land below a file");
                assert_eq!(
                    std::fs::read(&blocker).expect("read the blocking file"),
                    b"kept",
                    "the file is left as it was"
                );
            }
        })
        .await;
}

/// A read of a node's content that a cancel of the call stops between its fragments fails the
/// node's write as `Cancelled`.
#[tokio::test]
async fn a_node_whose_read_is_cancelled_fails_its_write_as_cancelled() {
    let dir = temp_dir();
    let (repository, node) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository = working_tree_repository(dir.path()).await;
            let content: Vec<u8> = (0..40 * 1024).map(|index| (index % 251) as u8).collect();
            let node = stored_node(&repository, &content, true, false).await;
            (repository, node)
        })
        .await;
    let cancellation = Cancellation::new();
    cancellation.cancel();

    let error = LORE_CONTEXT
        .scope(cancellable_test_execution(cancellation), async {
            let operation = repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation over the working tree");
            operation
                .write_node(repository.clone(), &node, &relative("file"))
                .await
        })
        .await
        .expect_err("the cancel stops the read");

    assert!(error.is_cancelled(), "{error}");
}

/// A node without the executable bit clears it from the file it overwrites, whose mode the
/// write keeps.
#[cfg(unix)]
#[tokio::test]
async fn a_written_node_clears_an_executable_bit_it_does_not_carry() {
    use std::os::unix::fs::PermissionsExt;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            let repository = working_tree_repository(dir.path()).await;
            let operation = repository
                .file_system()
                .begin_operation()
                .await
                .expect("beginning an operation over the working tree");
            let path = dir.path().join("tool");
            std::fs::write(&path, b"#!/bin/sh\n").expect("write the file");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("set the file's mode");

            let node = stored_node(&repository, b"plain content", false, false).await;
            let info = operation
                .write_node(repository.clone(), &node, &relative("tool"))
                .await
                .expect("writing the node");

            let mode = std::fs::metadata(&path)
                .expect("stat the file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o644, "the bit is cleared for everyone");
            assert_eq!(Some(false), info.executable());
        })
        .await;
}

/// An operation creates, writes and removes nothing at a path that reaches anywhere but an entry
/// below its root on some platform: one that steps up, one that opens with a Windows drive, which
/// on this platform names a place inside the root, and one that names the root itself.
#[tokio::test]
async fn an_operation_touches_nothing_at_a_path_that_leaves_its_root() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = temp_dir();
            let root = dir.path().join("root");
            std::fs::create_dir(&root).expect("create the root");
            let operation = os_operation(&root).await;

            let up = RelativePath::new().join("..").join("escape");
            let drive = RelativePath::new().join("Q:").join("planted");
            for (path, lands) in [(&up, dir.path().join("escape")), (&drive, root.join("Q:"))] {
                assert!(
                    operation
                        .create_dir_all(path)
                        .await
                        .is_err_and(|err| err.is_invalid_path()),
                    "{path} must be refused"
                );
                assert!(
                    operation
                        .write_file(path, bytes::Bytes::from_static(b"planted"))
                        .await
                        .is_err_and(|err| err.is_invalid_path()),
                    "{path} must be refused"
                );
                assert!(!lands.exists(), "nothing lands at {}", lands.display());
            }

            let victim = dir.path().join("victim");
            std::fs::write(&victim, b"kept").expect("write the file outside the root");
            let kept = root.join("kept");
            std::fs::write(&kept, b"kept").expect("write the file in the root");
            let up = RelativePath::new().join("..").join("victim");
            let itself = RelativePath::new().join(".");
            assert!(
                operation
                    .remove(&up)
                    .await
                    .is_err_and(|err| err.is_invalid_path()),
                "{up} must be refused"
            );
            assert!(
                operation
                    .remove_recursive(&itself)
                    .await
                    .is_err_and(|err| err.is_invalid_path()),
                "{itself} must be refused"
            );
            for file in [&victim, &kept] {
                assert_eq!(
                    std::fs::read(file).expect("read the file"),
                    b"kept",
                    "{} is left as it was",
                    file.display()
                );
            }
        })
        .await;
}

/// A batched read of whether paths hold directories answers each in order, in its own spelling:
/// a directory holds one, and nothing, a file or a path through a file none, as the trait's
/// default, one file-information read a path, answers too. The paths span more of the blocking
/// tasks the read takes than run at once, which answer in order.
#[tokio::test]
async fn directories_held_answers_each_path_in_order_as_one_read_a_path_does() {
    let dir = temp_dir();
    for index in 0..650 {
        std::fs::create_dir_all(dir.path().join(format!("d{index}/inner"))).expect("mkdir");
    }
    std::fs::write(dir.path().join("file"), b"data").expect("write file");
    let mut spelled = vec![
        "d0".to_string(),
        "d0/inner".to_string(),
        "gone".to_string(),
        "file".to_string(),
        "file/below".to_string(),
        "D1".to_string(),
    ];
    spelled.extend((0..1300).map(|index| format!("d{index}")));
    let paths: Arc<[RelativePath]> = spelled
        .iter()
        .map(|spelled| crate::helper::relative_path(spelled))
        .collect();
    let mut expected = vec![
        true,
        true,
        false,
        false,
        false,
        case_insensitive(dir.path()),
    ];
    expected.extend((0..1300).map(|index| index < 650));

    let root = dir.path().to_path_buf();
    let (batched, one_by_one) = LORE_CONTEXT
        .scope(setup_test_execution(), async move {
            let mut batched = Vec::new();
            os_operation(&root)
                .await
                .directories_held(paths.clone(), &mut batched)
                .await
                .expect("the batched read");
            let reading = crate::fs::filesystem_provider::TestFilesystemProvider::reading(&root);
            let operation = FilesystemProvider::begin_operation(&reading)
                .await
                .expect("an operation of the test provider");
            let mut one_by_one = Vec::new();
            operation
                .directories_held(paths, &mut one_by_one)
                .await
                .expect("the read a path at a time");
            (batched, one_by_one)
        })
        .await;
    assert_eq!(batched, expected);
    assert_eq!(one_by_one, expected);
}

/// A path a stat is refused permission for holds a directory in a batched read: it may be one the
/// user may not search, which no deletion took.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn directories_held_takes_a_path_refused_permission_as_held() {
    use std::os::unix::fs::PermissionsExt;

    // Safety: `geteuid` takes no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: no permission refuses root a stat");
        return;
    }
    let dir = temp_dir();
    std::fs::create_dir_all(dir.path().join("locked/inner")).expect("mkdir");
    std::fs::set_permissions(
        dir.path().join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .expect("lock the directory");
    let root = dir.path().to_path_buf();
    let held = LORE_CONTEXT
        .scope(setup_test_execution(), async move {
            let mut held = Vec::new();
            let read = os_operation(&root)
                .await
                .directories_held(
                    Arc::from([crate::helper::relative_path("locked/inner")]),
                    &mut held,
                )
                .await;
            (read.map(|()| held), root)
        })
        .await;
    std::fs::set_permissions(
        dir.path().join("locked"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("unlock the directory");
    assert_eq!(held.0.expect("the batched read"), [true]);
}
