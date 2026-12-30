// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use lore_base::test_util::TempDir;
use lore_io::priority::test_util::background_disk_priority;
use lore_io::priority::test_util::restorable_disk_priority;
use lore_io::priority::test_util::thread_disk_priority;
use lore_io::psync::*;

/// The shape of a Windows container bind-mount root: `mkdir` fails, but the target already
/// stats as a directory, so the failure is forgiven.
#[test]
fn forgive_existing_dir_forgives_a_failure_on_an_existing_directory() {
    let dir = lore_base::test_util::TempDir::new("lore-io-psync-forgive-");
    let synthetic_error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

    forgive_existing_dir(Err(synthetic_error), dir.path())
        .expect("an existing directory must not fail the caller");
}

#[test]
fn forgive_existing_dir_propagates_a_failure_on_a_file() {
    let dir = lore_base::test_util::TempDir::new("lore-io-psync-forgive-");
    let file_path = dir.path().join("blocker");
    std::fs::File::create(&file_path).expect("create blocker file");
    let synthetic_error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

    let error = forgive_existing_dir(Err(synthetic_error), &file_path)
        .expect_err("a file where a directory belongs must still fail");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn forgive_existing_dir_propagates_a_failure_on_a_missing_path() {
    let dir = lore_base::test_util::TempDir::new("lore-io-psync-forgive-");
    let missing_path = dir.path().join("nowhere");
    let synthetic_error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

    let error = forgive_existing_dir(Err(synthetic_error), &missing_path)
        .expect_err("a genuinely missing path must still fail");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn forgive_existing_dir_passes_success_through() {
    let dir = lore_base::test_util::TempDir::new("lore-io-psync-forgive-");

    forgive_existing_dir(Ok(()), dir.path()).expect("success must not become a failure");
}

/// A tree at `path` in a new directory, with a file in a nested directory and one at its top, and
/// the name beside it to rename it to.
fn tree() -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new("lore-io-psync-remove-in-background-");
    let path = dir.child("tree");
    std::fs::create_dir_all(path.join("a/b")).expect("create the tree");
    std::fs::write(path.join("a/b/file.txt"), b"content").expect("write a nested file");
    std::fs::write(path.join("top.txt"), b"content").expect("write a file at the top");
    let aside = dir.child("tree.aside");
    (dir, path, aside)
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

fn remove_tree(tree: &Path) -> io::Result<()> {
    std::fs::remove_dir_all(tree)
}

/// A rename refused with the code a mount point gives.
fn refused_as_a_mount_point(_from: &Path, _to: &Path) -> io::Result<()> {
    #[cfg(target_family = "unix")]
    let code = libc::EXDEV;
    #[cfg(target_family = "windows")]
    let code = windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE as i32;
    Err(io::Error::from_raw_os_error(code))
}

/// The codes a rename of a mount point fails with, and no others, tell a mount point.
#[test]
fn a_mount_point_is_told_by_the_codes_its_rename_fails_with() {
    #[cfg(target_family = "unix")]
    let (mount_point, other) = (
        [libc::EXDEV, libc::EBUSY],
        [libc::EACCES, libc::ENOENT, libc::ENOTEMPTY, libc::EPERM],
    );
    #[cfg(target_family = "windows")]
    let (mount_point, other) = {
        use windows_sys::Win32::Foundation::*;
        (
            [ERROR_NOT_SAME_DEVICE as i32],
            [
                ERROR_ACCESS_DENIED as i32,
                ERROR_FILE_NOT_FOUND as i32,
                ERROR_SHARING_VIOLATION as i32,
                ERROR_ALREADY_EXISTS as i32,
            ],
        )
    };
    for code in mount_point {
        assert!(
            is_mount_point_refusal(&io::Error::from_raw_os_error(code)),
            "{code}"
        );
    }
    for code in other {
        assert!(
            !is_mount_point_refusal(&io::Error::from_raw_os_error(code)),
            "{code}"
        );
    }
    assert!(!is_mount_point_refusal(&io::Error::from(
        io::ErrorKind::ResourceBusy
    )));
}

/// The tree is renamed aside and removed from there.
#[test]
fn a_tree_is_renamed_aside_and_removed() {
    let (_dir, path, aside) = tree();

    let (removed_from, removed) =
        remove_tree_in_background(path.clone(), Some(aside.clone()), rename, remove_tree);

    removed.expect("removes the tree");
    assert_eq!(removed_from, aside);
    assert!(!path.exists() && !aside.exists());
}

/// A mount point cannot be renamed, so its files are removed in place and nothing is renamed.
#[test]
fn a_mount_point_is_removed_in_place() {
    let (_dir, path, aside) = tree();

    let (removed_from, removed) = remove_tree_in_background(
        path.clone(),
        Some(aside.clone()),
        refused_as_a_mount_point,
        remove_tree,
    );

    removed.expect("removes the tree in place");
    assert_eq!(removed_from, path);
    assert!(!path.exists(), "the files are removed");
    assert!(!aside.exists(), "nothing was renamed aside");
}

/// A rename refused for any other reason removes nothing, and says the files are at the path.
#[test]
fn a_refused_rename_removes_nothing() {
    let (_dir, path, aside) = tree();

    let (removed_from, removed) = remove_tree_in_background(
        path.clone(),
        Some(aside.clone()),
        |_: &Path, _: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        |_: &Path| panic!("nothing is removed"),
    );

    assert_eq!(
        removed.expect_err("the rename fails").kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(removed_from, path);
    assert!(path.join("a/b/file.txt").exists());
}

/// A run that renamed the tree and then failed to remove it leaves the files aside, and a run
/// without a rename removes them from there and leaves a new directory at the freed path alone.
#[test]
fn a_run_after_a_failed_removal_removes_the_tree_from_aside() {
    let (_dir, path, aside) = tree();
    let (removed_from, removed) =
        remove_tree_in_background(path.clone(), Some(aside.clone()), rename, |_: &Path| {
            Err(io::Error::from(io::ErrorKind::ResourceBusy))
        });
    removed.expect_err("the removal fails");
    assert_eq!(removed_from, aside);
    assert!(!path.exists() && aside.join("a/b/file.txt").exists());
    std::fs::create_dir(&path).expect("make a new directory at the freed path");
    std::fs::write(path.join("new.txt"), b"new").expect("write a file in the new directory");

    let (removed_from, removed) = remove_tree_in_background(
        aside.clone(),
        None,
        |_: &Path, _: &Path| panic!("nothing is renamed"),
        remove_tree,
    );

    removed.expect("removes what the first run left");
    assert_eq!(removed_from, aside);
    assert!(!aside.exists());
    assert!(path.join("new.txt").exists(), "the new directory is kept");
}

/// A run that finds nothing at `path` has nothing to remove, and leaves whatever is at `aside`.
#[test]
fn a_missing_path_leaves_the_aside_name_alone() {
    let (_dir, path, aside) = tree();
    std::fs::rename(&path, &aside).expect("put the tree at the aside name");

    let (removed_from, removed) =
        remove_tree_in_background(path.clone(), Some(aside.clone()), rename, |_: &Path| {
            panic!("nothing is removed")
        });

    removed.expect("a missing path counts as removed");
    assert_eq!(removed_from, path);
    assert!(aside.join("a/b/file.txt").exists());
}

/// The rename and every removal run at background disk priority, renamed aside or in place, and
/// the thread has its own priority back once the job ends.
#[test]
fn the_job_runs_at_background_disk_priority() {
    for in_place in [false, true] {
        let (_dir, path, aside) = tree();
        let before = thread_disk_priority();
        let seen = RefCell::new(Vec::new());

        let (_, removed) = remove_tree_in_background(
            path,
            Some(aside),
            |from: &Path, to: &Path| {
                seen.borrow_mut().push(thread_disk_priority());
                if in_place {
                    refused_as_a_mount_point(from, to)
                } else {
                    rename(from, to)
                }
            },
            |tree: &Path| {
                seen.borrow_mut().push(thread_disk_priority());
                remove_tree(tree)
            },
        );

        removed.expect("removes the tree");
        let seen = seen.into_inner();
        assert_eq!(seen.len(), 2, "renamed once and removed one tree");
        assert!(
            seen.iter()
                .all(|priority| *priority == background_disk_priority()),
            "{seen:?}"
        );
        assert_eq!(thread_disk_priority(), before.map(restorable_disk_priority));
    }
}

/// Creates a junction at `link` to the directory `target`, which Windows does without a privilege.
#[cfg(target_family = "windows")]
fn junction(link: &Path, target: &Path) {
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run mklink");
    assert!(created.status.success(), "mklink /J failed: {created:?}");
}

/// A junction carries the mount-point tag, as a volume mounted in a folder does, so it is a
/// mount folder; a plain directory is not, and a missing path is not found.
#[cfg(target_family = "windows")]
#[test]
fn a_junction_is_a_mount_folder_and_a_directory_is_not() {
    let (dir, path, _aside) = tree();
    let link = dir.child("link");
    junction(&link, &path);

    assert!(is_mount_folder(&link).expect("read the junction"));
    assert!(!is_mount_folder(&path).expect("read the directory"));
    assert_eq!(
        is_mount_folder(&dir.child("missing"))
            .expect_err("nothing is there")
            .kind(),
        io::ErrorKind::NotFound
    );
}

/// A mount folder is not renamed, which would move the junction without the files it leads to:
/// the files are removed through it, and the junction and the directory it leads to are kept.
#[cfg(target_family = "windows")]
#[test]
fn a_mount_folder_is_emptied_in_place_and_kept() {
    let (dir, target, _) = tree();
    let path = dir.child("link");
    let aside = dir.child("link.aside");
    junction(&path, &target);

    let (removed_from, removed) = remove_tree_in_background(
        path.clone(),
        Some(aside.clone()),
        |_: &Path, _: &Path| panic!("a mount folder is not renamed"),
        remove_tree,
    );

    removed.expect("removes the files through the junction");
    assert_eq!(removed_from, path);
    assert!(!aside.exists(), "nothing was renamed aside");
    assert!(
        is_mount_folder(&path).expect("the junction is kept"),
        "the junction is kept"
    );
    let left: Vec<_> = std::fs::read_dir(&target)
        .expect("the directory the junction leads to is kept")
        .collect();
    assert!(left.is_empty(), "the files are removed: {left:?}");
}

/// An entry counts as one the system keeps at a volume root only when it is both hidden and
/// system.
#[cfg(target_family = "windows")]
#[test]
fn only_a_hidden_system_entry_is_kept_at_a_volume_root() {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SYSTEM;

    assert!(is_hidden_system(
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
    ));
    assert!(is_hidden_system(
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_DIRECTORY
    ));
    assert!(!is_hidden_system(FILE_ATTRIBUTE_HIDDEN));
    assert!(!is_hidden_system(
        FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_DIRECTORY
    ));
    assert!(!is_hidden_system(0));
}

/// The root of a drive is a volume root; a junction to an ordinary directory, and the directory,
/// are not.
#[cfg(target_family = "windows")]
#[test]
fn a_junction_to_a_directory_is_not_a_volume_root() {
    let (dir, path, _aside) = tree();
    let link = dir.child("link");
    junction(&link, &path);

    assert!(!is_volume_root(&link));
    assert!(!is_volume_root(&path));
    let drive_root = path.ancestors().last().expect("the path has a root");
    assert!(
        is_volume_root(drive_root),
        "{drive_root:?} is a volume root"
    );
}

/// A junction to an ordinary directory has its hidden and system entries removed with the rest.
#[cfg(target_family = "windows")]
#[test]
fn a_junction_to_a_directory_removes_its_hidden_system_entries() {
    let (dir, target, _) = tree();
    let path = dir.child("link");
    let aside = dir.child("link.aside");
    junction(&path, &target);
    let marked = std::process::Command::new("attrib")
        .args(["+H", "+S"])
        .arg(target.join("top.txt"))
        .output()
        .expect("run attrib");
    assert!(marked.status.success(), "attrib failed: {marked:?}");

    let (_, removed) = remove_tree_in_background(
        path.clone(),
        Some(aside),
        |_: &Path, _: &Path| panic!("a mount folder is not renamed"),
        remove_tree,
    );

    removed.expect("removes the files through the junction");
    let left: Vec<_> = std::fs::read_dir(&target)
        .expect("the directory the junction leads to is kept")
        .collect();
    assert!(left.is_empty(), "the files are removed: {left:?}");
}

/// A creation in an existing parent makes the directory, takes an existing one as success, and
/// fails with `NotFound` under a missing parent, which it doesn't make.
#[test]
fn a_creation_in_an_existing_parent_makes_no_parent() {
    let root = TempDir::new("lore-io-dir-in-parent-");
    let dir = root.join("dir");
    let missing = root.join("missing");

    lore_io::create_dir_in_existing_parent(&dir).expect("create the directory");
    lore_io::create_dir_in_existing_parent(&dir).expect("an existing directory is success");
    let under_missing = lore_io::create_dir_in_existing_parent(&missing.join("dir"));

    assert!(dir.is_dir());
    assert_eq!(
        under_missing.map_err(|err| err.kind()),
        Err(io::ErrorKind::NotFound)
    );
    assert!(!missing.exists(), "the missing parent isn't made");
}

/// The directories a private creation makes, the leaf and every missing parent, have mode
/// `0o700`, and an existing directory at the path is success.
#[cfg(target_family = "unix")]
#[test]
fn a_private_creation_makes_each_missing_directory_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempDir::new("lore-io-private-dirs-");
    let leaf = root.join("a").join("b").join("c");

    lore_io::create_dir_all_private(&leaf).expect("create the directories");
    lore_io::create_dir_all_private(&leaf).expect("an existing directory is success");

    for dir in [root.join("a"), root.join("a").join("b"), leaf] {
        let mode = std::fs::metadata(&dir).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
    }
}

/// A private creation refuses a file at its path.
#[test]
fn a_private_creation_refuses_a_file_at_its_path() {
    let root = TempDir::new("lore-io-private-dirs-file-");
    let file = root.join("file");
    std::fs::write(&file, b"file").expect("write a file");

    lore_io::create_dir_all_private(&file).expect_err("a file is not a directory");
    lore_io::create_dir_all_private(&file.join("below")).expect_err("a file has no children");
}

/// A private creation in a directory its caller can write but not read creates the directory,
/// then fails to open its parent to flush it, and reports that failure, as does a plain flush of
/// that parent.
#[cfg(target_family = "unix")]
#[test]
fn a_private_creation_reports_a_failed_flush() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = TempDir::new("lore-io-private-dirs-unflushable-");
    let parent = root.join("parent");
    std::fs::create_dir(&parent).expect("create the parent");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300))
        .expect("make the parent unreadable");

    let created = lore_io::create_dir_all_private(&parent.join("child"));
    let flushed = lore_io::sync_dir(&parent);

    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
        .expect("make the parent readable again");
    assert_eq!(
        created.map_err(|err| err.kind()),
        Err(io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        flushed.map_err(|err| err.kind()),
        Err(io::ErrorKind::PermissionDenied)
    );
    assert!(parent.join("child").is_dir());
}

/// On macOS, a private creation flushes each directory it creates into through `F_FULLFSYNC`.
#[cfg(target_os = "macos")]
#[test]
fn a_private_creation_flushes_with_a_full_sync_on_macos() {
    let root = TempDir::new("lore-io-private-dirs-full-sync-");

    let before = test_util::full_syncs_on_this_thread();
    lore_io::create_dir_all_private(&root.join("a").join("b")).expect("create the directories");

    assert!(test_util::full_syncs_on_this_thread() >= before + 2);
}

/// An ordered atomic write replaces the target with exactly the new contents and leaves no
/// temporary file behind.
#[test]
fn an_ordered_atomic_write_replaces_the_target_whole() {
    let root = TempDir::new("lore-io-ordered-write-");
    let target = root.join("target");
    let temporary = root.join("target.tmp");
    std::fs::write(&target, b"old contents, longer than the new").expect("write the old target");

    write_file_atomically_ordered(
        &write_options(),
        &temporary,
        &target,
        vec![b"new ".to_vec(), b"contents".to_vec()],
    )
    .expect("write");

    assert_eq!(std::fs::read(&target).expect("read"), b"new contents");
    assert!(!temporary.exists());
}

/// The options of the write tests: create the file, or truncate the one there.
fn write_options() -> lore_io::OpenOptions {
    lore_io::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
}

/// A durable write in place replaces what the file held with exactly the new contents.
#[test]
fn a_durable_write_in_place_holds_exactly_its_contents() {
    let root = TempDir::new("lore-io-in-place-write-");
    let target = root.join("target");
    std::fs::write(&target, b"old contents, longer than the new").expect("write the old target");

    write_file_in_place_durable(
        &write_options(),
        &target,
        vec![b"new ".to_vec(), b"contents".to_vec()],
    )
    .expect("write");

    assert_eq!(std::fs::read(&target).expect("read"), b"new contents");
}

/// On macOS, an ordered atomic write flushes its temporary file with one `F_BARRIERFSYNC` and,
/// where the barrier succeeds, no `F_FULLFSYNC`.
#[cfg(target_os = "macos")]
#[test]
fn an_ordered_atomic_write_flushes_with_one_barrier_on_macos() {
    let root = TempDir::new("lore-io-ordered-write-barrier-");

    let flushes = test_util::flushes_of(test_util::BarrierAnswer::Succeeds, || {
        write_file_atomically_ordered(
            &write_options(),
            &root.join("ordered.tmp"),
            &root.join("ordered"),
            vec![b"ordered".to_vec()],
        )
        .expect("write the ordered file");
    });

    assert_eq!(flushes, (1, 0));
}

/// On macOS, a durable atomic write flushes its temporary file with one `F_FULLFSYNC` and no
/// barrier.
#[cfg(target_os = "macos")]
#[test]
fn a_durable_atomic_write_flushes_with_one_full_sync_on_macos() {
    let root = TempDir::new("lore-io-durable-write-full-sync-");

    let flushes = test_util::flushes_of(test_util::BarrierAnswer::Succeeds, || {
        write_file_atomically_durable(
            &write_options(),
            &root.join("durable.tmp"),
            &root.join("durable"),
            vec![b"durable".to_vec()],
        )
        .expect("write the durable file");
    });

    assert_eq!(flushes, (0, 1));
}

/// On macOS, a durable write in place flushes its file with one `F_FULLFSYNC` and no barrier.
#[cfg(target_os = "macos")]
#[test]
fn a_durable_write_in_place_flushes_with_one_full_sync_on_macos() {
    let root = TempDir::new("lore-io-in-place-write-full-sync-");

    let flushes = test_util::flushes_of(test_util::BarrierAnswer::Succeeds, || {
        write_file_in_place_durable(
            &write_options(),
            &root.join("in-place"),
            vec![b"in place".to_vec()],
        )
        .expect("write the file");
    });

    assert_eq!(flushes, (0, 1));
}

/// On macOS, an ordered flush makes one real `F_BARRIERFSYNC`, and one `F_FULLFSYNC` after it only
/// where the volume of the test's directory refuses the barrier.
#[cfg(target_os = "macos")]
#[test]
fn an_ordered_flush_falls_back_only_where_the_volume_refuses_the_barrier_on_macos() {
    use std::os::fd::AsRawFd;

    let root = TempDir::on_disk("lore-io-barrier-real-");
    let probe = std::fs::File::create(root.join("probe")).expect("create the probe");
    // SAFETY: the descriptor is open for the duration of the call.
    let probed = unsafe { libc::fcntl(probe.as_raw_fd(), libc::F_BARRIERFSYNC) };
    let refused = probed == -1
        && matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
        );
    let file = std::fs::File::create(root.join("file")).expect("create the file");

    let flushes = test_util::flushes_of(test_util::BarrierAnswer::Made, || {
        lore_io::sync_ordered(&file).expect("flush the file");
    });

    assert_eq!(flushes, (1, usize::from(refused)));
}

/// On macOS, a file system that refuses the barrier as unsupported has the file flushed with
/// `F_FULLFSYNC` in its place, and the flush succeeds.
#[cfg(target_os = "macos")]
#[test]
fn a_refused_barrier_falls_back_to_a_full_sync_on_macos() {
    let root = TempDir::new("lore-io-barrier-refused-");
    let file = std::fs::File::create(root.join("file")).expect("create the file");

    for errno in [libc::ENOTSUP, libc::ENOTTY, libc::EINVAL] {
        let flushes = test_util::flushes_of(test_util::BarrierAnswer::Fails(errno), || {
            lore_io::sync_ordered(&file).expect("flush the file");
        });

        assert_eq!(flushes, (1, 1), "errno {errno}");
    }
}

/// On macOS, a barrier that fails for another reason fails the flush with that error, and makes
/// no full flush.
#[cfg(target_os = "macos")]
#[test]
fn a_failed_barrier_fails_the_flush_on_macos() {
    let root = TempDir::new("lore-io-barrier-failed-");
    let file = std::fs::File::create(root.join("file")).expect("create the file");
    let mut flushed = Ok(());

    let flushes = test_util::flushes_of(test_util::BarrierAnswer::Fails(libc::EIO), || {
        flushed = lore_io::sync_ordered(&file);
    });

    assert_eq!(
        flushed.map_err(|err| err.raw_os_error()),
        Err(Some(libc::EIO))
    );
    assert_eq!(flushes, (1, 0));
}

/// On macOS, an ordered atomic write whose barrier fails returns the failure, removes its
/// temporary file and leaves the target with its old contents.
#[cfg(target_os = "macos")]
#[test]
fn an_ordered_atomic_write_whose_flush_fails_keeps_the_old_target_on_macos() {
    let root = TempDir::new("lore-io-ordered-write-failed-flush-");
    let target = root.join("target");
    let temporary = root.join("target.tmp");
    std::fs::write(&target, b"old contents").expect("write the old target");
    let mut written = Ok(());

    test_util::flushes_of(test_util::BarrierAnswer::Fails(libc::EIO), || {
        written = write_file_atomically_ordered(
            &write_options(),
            &temporary,
            &target,
            vec![b"new contents".to_vec()],
        );
    });

    assert_eq!(
        written.map_err(|err| err.raw_os_error()),
        Err(Some(libc::EIO))
    );
    assert!(!temporary.exists());
    assert_eq!(std::fs::read(&target).expect("read"), b"old contents");
}
