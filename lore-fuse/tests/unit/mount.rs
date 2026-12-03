// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use lore_base::test_util::TempDir;
use lore_fuse::FuseError;
use lore_fuse::mount::MountAccess;
use lore_fuse::mount::MountOptions;
use lore_fuse::mount::is_stale_mount;
use lore_fuse::mount::mount;
use lore_fuse::mount::mount_with_access;
use lore_fuse::mount::test_util::PlantedBusyWindow;
use lore_fuse::mount::unmount_path;
use lore_fuse::mount::unmount_path_retrying_busy;
use lore_fuse::mount::*;
use lore_fuse::skip_without_fuse;
use lore_fuse::test_support::SOURCE_DESKTOP_SERVICES_SKIP;

/// A mount is found by its source wherever it is listed: under a renamed parent, beneath or
/// above another mount at the same path, past any number of optional fields, and with the
/// kernel's octal escapes. A source that only appears inside a path is not a mount of it.
#[test]
fn the_mount_table_lists_a_mount_by_its_source() {
    let table = b"22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
        901 22 0:160 / /tmp/renamed\\040dir/clone rw,nosuid shared:1304 - fuse.lore lore:0aaa rw,user_id=1000\n\
        902 901 0:161 / /tmp/renamed\\040dir/clone rw shared:1305 master:7 - fuse.lore lore:0bbb rw\n\
        903 22 0:162 / /tmp/lore:0ccc rw - tmpfs tmpfs rw\n\
        904 22 0:163 / /tmp/odd rw - fuse.lore odd\\040source rw\n";

    assert!(
        mount_table_lists(table, "lore:0aaa"),
        "under a renamed parent"
    );
    assert!(mount_table_lists(table, "lore:0bbb"), "stacked on another");
    assert!(mount_table_lists(table, "odd source"), "an escaped source");
    assert!(
        !mount_table_lists(table, "lore:0ccc"),
        "a source only in a path"
    );
    assert!(
        !mount_table_lists(table, "lore:0aa"),
        "a prefix of a source"
    );
    assert!(!mount_table_lists(b"", "lore:0aaa"), "an empty table");
}

#[test]
fn unprivileged_unmount_failure_reports_fusermount_not_umount2() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 || locate_fusermount3().is_none() {
        return;
    }
    let dir = lore_base::test_util::TempDir::new("lore-fuse-unmount-error-test-");

    let error = unmount_path(dir.path(), false).expect_err("nothing is mounted there");

    let text = error.to_string();
    assert!(
        !text.contains("umount2"),
        "an unprivileged caller must see fusermount3's reason, not a masking EPERM: {text}"
    );
}

/// A plain unmount of a path where nothing is mounted fails at once and not as busy, though the
/// path, which `fusermount3` repeats in its report, holds the word.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_unmount_of_an_unmounted_path_named_busy_is_not_retried() {
    if locate_fusermount3().is_none() {
        return;
    }
    let dir = TempDir::new("lore-fuse-busybox-");
    let window = Duration::from_secs(4);
    let _planted = PlantedBusyWindow::new(dir.path(), window);

    let started = Instant::now();
    let unmounted = unmount_path_retrying_busy(dir.path(), started).await;

    assert!(
        matches!(unmounted, Err(FuseError::UnmountFailed(_))),
        "nothing mounted is not busy: {unmounted:?}"
    );
    assert!(
        started.elapsed() < window,
        "an unmount that is not busy must not be retried"
    );
}

#[test]
fn missing_fusermount_gives_named_error() {
    let options = MountOptions {
        fsname: "lore:test".to_string(),
        max_read: 1 << 20,
        fusermount: Some(PathBuf::from("/nonexistent")),
    };

    let error = options.fusermount_path().expect_err("must be missing");

    assert!(matches!(error, FuseError::FusermountMissing));
}

thread_local! {
    /// The forks this thread has started, which [`count_fork`] counts.
    static FORKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

extern "C" fn count_fork() {
    FORKS.with(|forks| forks.set(forks.get() + 1));
}

/// A mount starts `fusermount3` without forking this process: while a fork copies the process's
/// memory, the child holds every file the process has open, on its own mounts too, and an
/// unmount of one of them fails as busy.
#[test]
fn a_mount_starts_fusermount3_without_forking() {
    static COUNTING: std::sync::Once = std::sync::Once::new();
    // SAFETY: `count_fork` only updates a thread-local counter, which is safe before a fork.
    COUNTING.call_once(|| unsafe {
        assert_eq!(libc::pthread_atfork(Some(count_fork), None, None), 0);
    });
    let stand_in = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join("true"))
        .find(|candidate| candidate.is_file())
        .expect("true on PATH");
    let dir = TempDir::new("lore-fuse-spawn-test-");
    let options = MountOptions {
        fsname: "none".to_string(),
        max_read: 1 << 20,
        // Exits without sending a descriptor, so the mount fails once it has started it.
        fusermount: Some(stand_in),
    };
    let forks = FORKS.with(std::cell::Cell::get);

    let Err(error) = mount_via_fusermount(dir.path(), &options, MountAccess::ReadOnly) else {
        panic!("true sends no descriptor");
    };

    assert!(matches!(error, FuseError::MountFailed(_)), "{error}");
    assert_eq!(
        FORKS.with(std::cell::Cell::get),
        forks,
        "starting fusermount3 forked this process"
    );
}

#[test]
fn options_string_matches_spec() {
    let options = MountOptions {
        fsname: "lore:abc".to_string(),
        max_read: 1 << 20,
        fusermount: None,
    };

    assert_eq!(
        options.option_string_for(MountAccess::ReadOnly),
        "ro,default_permissions,max_read=1048576,fsname=lore:abc,subtype=lore,noatime"
    );
}

#[test]
fn access_defaults_to_read_only() {
    assert_eq!(MountAccess::default(), MountAccess::ReadOnly);
}

#[test]
fn read_write_option_string_drops_only_ro() {
    let options = MountOptions {
        fsname: "lore:abc".to_string(),
        max_read: 1 << 20,
        fusermount: None,
    };

    assert_eq!(
        options.option_string_for(MountAccess::ReadWrite),
        "default_permissions,max_read=1048576,fsname=lore:abc,subtype=lore,noatime"
    );
}

#[test]
fn privileged_mount_flags_carry_rdonly_only_for_read_only() {
    let common = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOATIME;
    assert_eq!(
        privileged_mount_flags(MountAccess::ReadOnly),
        common | libc::MS_RDONLY
    );
    assert_eq!(privileged_mount_flags(MountAccess::ReadWrite), common);
}

// Real mounts through `fusermount3` against this machine's `/dev/fuse`. Gated by
// `skip_without_fuse!`; when they run, they run for real (no mocked kernel).

/// Lazily unmounts `path` on drop, so a test that panics midway never leaves a mount behind
/// for the next run to trip over.
struct PathUnmountGuard(PathBuf);

impl Drop for PathUnmountGuard {
    fn drop(&mut self) {
        let _ = unmount_path(&self.0, true);
    }
}

/// The fstype `/proc/self/mountinfo` records for whatever is mounted at `path`, if anything.
fn mounted_fstype(path: &Path) -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    mountinfo.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        let mount_point = *fields.get(4)?;
        if Path::new(mount_point) != path {
            return None;
        }
        let dash = fields.iter().position(|&field| field == "-")?;
        fields.get(dash + 1).map(|fstype| fstype.to_string())
    })
}

/// Whether `fd` closes on exec.
fn closes_on_exec(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: `fcntl` only reads the flags of a descriptor the borrow keeps open.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFD): {}",
        std::io::Error::last_os_error()
    );
    flags & libc::FD_CLOEXEC != 0
}

/// Both ends of the socket pair `fusermount3` answers over close on exec as created, so a process
/// another thread starts during a mount inherits neither.
#[test]
fn fusermount_socketpair_ends_close_on_exec() {
    let (parent_end, child_end) = fusermount_socketpair().expect("socketpair");
    assert!(
        closes_on_exec(parent_end.as_fd()),
        "this process's end must close on exec"
    );
    assert!(
        closes_on_exec(child_end.as_fd()),
        "fusermount3's end must close on exec; the spawn gives the child a duplicate as its stdin"
    );
}

/// The per-mount options `/proc/self/mountinfo` records for `path`, if mounted.
fn mount_options(path: &Path) -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    mountinfo.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        if Path::new(*fields.get(4)?) != path {
            return None;
        }
        fields.get(5).map(|options| options.to_string())
    })
}

mod needs_fuse {
    use super::*;

    #[test]
    fn mount_appears_in_mountinfo_as_fuse_lore_then_unmounts() {
        skip_without_fuse!();

        let dir = TempDir::new("lore-fuse-mount-test-");
        let options = MountOptions {
            // Nothing answers INIT here, so a desktop service probing the new mount would block in it
            // and hold it busy, failing the plain unmount.
            fsname: SOURCE_DESKTOP_SERVICES_SKIP.to_string(),
            max_read: 1 << 20,
            fusermount: None,
        };

        let mount_handle = mount(dir.path(), &options).expect("mount");
        let guard = PathUnmountGuard(dir.path().to_path_buf());

        assert_eq!(mounted_fstype(dir.path()).as_deref(), Some("fuse.lore"));

        mount_handle.unmount(false).expect("unmount");
        assert_eq!(mounted_fstype(dir.path()), None);

        drop(guard);
    }

    /// A process started while the mount is up does not inherit its device fd, which would keep the
    /// connection open after the session ends.
    #[test]
    fn mount_device_fd_closes_on_exec() {
        skip_without_fuse!();

        let dir = TempDir::new("lore-fuse-mount-cloexec-test-");
        let options = MountOptions {
            fsname: SOURCE_DESKTOP_SERVICES_SKIP.to_string(),
            max_read: 1 << 20,
            fusermount: None,
        };
        let mount_handle = mount(dir.path(), &options).expect("mount");
        let guard = PathUnmountGuard(dir.path().to_path_buf());

        assert!(
            closes_on_exec(mount_handle.device_fd()),
            "the device fd must close on exec"
        );

        drop(guard);
    }

    #[test]
    fn read_write_mount_is_rw_and_the_default_mount_is_ro() {
        skip_without_fuse!();

        let options = MountOptions {
            fsname: "lore:access".to_string(),
            max_read: 1 << 20,
            fusermount: None,
        };

        let ro_dir = TempDir::new("lore-fuse-mount-ro-test-");
        let ro = mount(ro_dir.path(), &options).expect("read-only mount");
        let ro_guard = PathUnmountGuard(ro_dir.path().to_path_buf());
        let rw_dir = TempDir::new("lore-fuse-mount-rw-test-");
        let rw = mount_with_access(rw_dir.path(), &options, MountAccess::ReadWrite)
            .expect("read-write mount");
        let rw_guard = PathUnmountGuard(rw_dir.path().to_path_buf());

        let ro_options = mount_options(ro_dir.path()).expect("read-only mount is listed");
        let rw_options = mount_options(rw_dir.path()).expect("read-write mount is listed");
        assert_eq!(ro_options.split(',').next(), Some("ro"), "{ro_options}");
        assert_eq!(rw_options.split(',').next(), Some("rw"), "{rw_options}");

        ro.unmount(true).expect("unmount read-only");
        rw.unmount(true).expect("unmount read-write");
        drop(ro_guard);
        drop(rw_guard);
    }

    #[test]
    fn stale_mount_detected_after_fd_close() {
        skip_without_fuse!();

        let dir = TempDir::new("lore-fuse-stale-test-");
        let options = MountOptions {
            fsname: "lore:stale".to_string(),
            max_read: 1 << 20,
            fusermount: None,
        };

        let mount_handle = mount(dir.path(), &options).expect("mount");
        let guard = PathUnmountGuard(dir.path().to_path_buf());

        // Dropping the handle without calling `unmount` closes its sole device fd while the
        // mountpoint itself stays attached: exactly the "stale" state `is_stale_mount` detects.
        drop(mount_handle);

        assert!(is_stale_mount(dir.path()));

        drop(guard);
        assert_eq!(mounted_fstype(dir.path()), None);
    }
}
