// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::Cell;
use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use lore_io::clone::Capacity;
use lore_server::util::local_store_monitor::*;

#[test]
fn a_path_under_a_root_is_under_it() {
    let roots = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];

    assert!(is_under_any(Path::new("/tmp/lore-server"), &roots));
    assert!(is_under_any(Path::new("/var/tmp/lore-server"), &roots));
}

#[test]
fn a_root_is_under_itself() {
    let roots = vec![PathBuf::from("/tmp")];

    assert!(is_under_any(Path::new("/tmp"), &roots));
}

#[test]
fn a_path_outside_every_root_is_not_under_any() {
    let roots = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];

    assert!(!is_under_any(Path::new("/srv/lore/store"), &roots));
}

#[test]
fn a_root_matches_only_on_whole_components() {
    let roots = vec![PathBuf::from("/var")];

    assert!(!is_under_any(Path::new("/variable/lore-server"), &roots));
}

/// Forward slashes so the components split alike on every platform.
#[test]
fn a_differently_cased_root_matches() {
    assert!(starts_with_components(
        Path::new("/Users/u/appdata/local/temp/lore-server"),
        Path::new("/Users/u/AppData/Local/Temp"),
    ));
}

#[test]
fn ignoring_case_still_matches_only_whole_components() {
    assert!(!starts_with_components(
        Path::new("/VARIABLE/lore-server"),
        Path::new("/var"),
    ));
}

#[test]
fn a_root_longer_than_the_path_does_not_match() {
    assert!(!starts_with_components(
        Path::new("/tmp"),
        Path::new("/tmp/lore-server"),
    ));
}

/// Mirrors macOS, where a store at `/tmp` is caught only by the
/// conventional roots.
#[test]
fn a_per_user_temp_dir_does_not_hide_the_conventional_roots() {
    let roots = vec![
        PathBuf::from("/var/folders/ab/cd1234/T"),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ];

    assert!(is_under_any(Path::new("/tmp/lore-server"), &roots));
    assert!(is_under_any(
        Path::new("/var/folders/ab/cd1234/T/lore-server"),
        &roots
    ));
}

#[test]
fn temporary_roots_carry_the_system_temp_dir() {
    assert!(temporary_roots().contains(&std::env::temp_dir()));
}

/// Mirrors macOS, where `/tmp` and `/var` are symlinks into `/private`.
#[cfg(unix)]
#[test]
fn a_symlinked_root_is_carried_in_both_forms() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-symlink-");
    let target = dir.child("target");
    let link = dir.child("link");
    std::fs::create_dir(&target).expect("create target directory");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");

    let roots = with_real_locations([link.clone()]);

    assert!(roots.contains(&link));
    assert!(roots.contains(&target.canonicalize().expect("resolve target")));
}

#[cfg(unix)]
#[test]
fn a_path_under_a_symlinked_root_is_matched_before_it_exists() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-unborn-");
    let target = dir.child("target");
    let link = dir.child("link");
    std::fs::create_dir(&target).expect("create target directory");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");

    let roots = with_real_locations([link]);
    let store = target
        .canonicalize()
        .expect("resolve target")
        .join("lore-server");

    assert!(!store.exists());
    assert!(is_under_any(&store, &roots));
}

#[test]
fn a_directory_in_the_system_temp_dir_is_temporary() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-temporary-");

    assert!(is_temporary_path(dir.path()));
}

#[test]
fn a_persistent_path_is_not_temporary() {
    assert!(!is_temporary_path(Path::new("/srv/lore/store")));
}

/// A lexical prefix says nothing once `..` is involved.
#[test]
fn a_parent_component_leading_out_of_the_temp_dir_is_not_temporary() {
    assert!(!is_temporary_path(&std::env::temp_dir().join("..")));
}

#[test]
fn a_parent_component_is_settled_against_the_filesystem() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-parent-");
    let inside = dir.child("inside");
    std::fs::create_dir(&inside).expect("create directory");

    let through_parent = inside.join("..").join("inside").join("store");
    let settled = real_location(&inside)
        .expect("resolve directory")
        .join("store");

    assert!(!through_parent.exists());
    assert_eq!(resolved_location(&through_parent), settled);
}

#[test]
fn a_path_list_separates_paths_with_commas() {
    let stores = [
        StoreReading {
            path: Path::new("/data/immutable"),
            available_bytes: 0,
        },
        StoreReading {
            path: Path::new("/data/mutable"),
            available_bytes: 0,
        },
    ];

    assert_eq!(
        PathList(&stores).to_string(),
        "/data/immutable, /data/mutable"
    );
}

/// `TMPDIR=""` makes `std::env::temp_dir()` empty, and a root that matched
/// every path would report every store as ephemeral.
#[test]
fn an_empty_root_matches_nothing() {
    assert!(!starts_with_components(
        Path::new("/srv/lore/store"),
        Path::new(""),
    ));
    assert!(!is_under_any(
        Path::new("/srv/lore/store"),
        &[PathBuf::new()]
    ));
}

fn plainly(path: &str) -> PathBuf {
    plain_prefix(PathBuf::from(path))
}

/// Windows canonicalization spells a drive verbatim, the configuration does
/// not, and a store on a drive matches no temporary root until the two agree.
#[test]
fn a_verbatim_disk_is_spelled_as_the_configuration_spells_it() {
    assert_eq!(
        plainly(r"\\?\C:\lore\store"),
        PathBuf::from(r"C:\lore\store")
    );
}

#[test]
fn a_verbatim_share_is_spelled_as_the_configuration_spells_it() {
    assert_eq!(
        plainly(r"\\?\UNC\server\share\store"),
        PathBuf::from(r"\\server\share\store")
    );
}

/// A volume name has no plain spelling to fall back on.
#[test]
fn a_verbatim_volume_name_stands() {
    let volume = r"\\?\Volume{b75e2c83-0000-0000-0000-602f00000000}\store";

    assert_eq!(plainly(volume), PathBuf::from(volume));
}

#[test]
fn a_path_carrying_no_verbatim_prefix_stands() {
    assert_eq!(plainly("/srv/lore/store"), PathBuf::from("/srv/lore/store"));
}

/// A volume key read from the first component under the root, so `/data/one`
/// and `/data/two` share a volume and `/srv/one` is on another, whatever the
/// host mounts.
fn first_component(path: &Path) -> io::Result<String> {
    path.components()
        .nth(1)
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

/// A capacity of `available` bytes free out of a total of 1 TiB.
fn capacity(available: u64) -> Capacity {
    Capacity {
        available,
        total: 1 << 40,
    }
}

/// A capacity that answers `bytes` free for every path, recording each path
/// read.
struct SpaceReader {
    bytes: u64,
    read: RefCell<Vec<PathBuf>>,
}

impl SpaceReader {
    fn new(bytes: u64) -> Self {
        Self {
            bytes,
            read: RefCell::new(Vec::new()),
        }
    }

    fn read(&self, path: &Path) -> io::Result<Capacity> {
        self.read.borrow_mut().push(path.to_path_buf());
        Ok(capacity(self.bytes))
    }

    fn paths_read(&self) -> Vec<PathBuf> {
        self.read.borrow().clone()
    }
}

/// The stores on each volume a check found.
fn stores_by_volume<K>(volumes: &Volumes<'_, K>) -> Vec<Vec<PathBuf>> {
    volumes
        .iter()
        .map(|volume| {
            volume
                .stores
                .iter()
                .map(|store| store.path.to_path_buf())
                .collect()
        })
        .collect()
}

/// Four stores on the volume of one directory are each read at their own path
/// and reported together: the check reads the stores' paths and no other.
#[test]
fn stores_on_one_volume_are_read_at_their_paths_and_reported_together() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-one-volume-");
    let paths: Vec<PathBuf> = ["one", "two", "three", "four"]
        .into_iter()
        .map(|name| dir.child(name))
        .collect();
    for path in &paths {
        std::fs::create_dir(path).expect("create store directory");
    }
    let space = SpaceReader::new(50);

    let volumes = volumes_holding(
        &paths,
        lore_io::clone::volume_key_of,
        |path| space.read(path),
        &mut [false; 4],
    );

    assert_eq!(space.paths_read(), paths);
    assert_eq!(stores_by_volume(&volumes), vec![paths.clone()]);
    assert_eq!(volumes[0].available_bytes, 50);
}

#[test]
fn stores_on_separate_volumes_are_read_apart() {
    let paths = [
        PathBuf::from("/data/immutable"),
        PathBuf::from("/srv/mutable"),
        PathBuf::from("/data/cache"),
    ];
    let space = SpaceReader::new(50);

    let volumes = volumes_holding(
        &paths,
        first_component,
        |path| space.read(path),
        &mut [false; 3],
    );

    assert_eq!(space.paths_read(), paths);
    assert_eq!(
        stores_by_volume(&volumes),
        vec![
            vec![paths[0].clone(), paths[2].clone()],
            vec![paths[1].clone()],
        ]
    );
}

/// A repeated path joins the volume rather than opening a second one.
/// `start_local_store_monitor` drops duplicates before the check runs.
#[test]
fn a_repeated_path_joins_the_volume_it_already_sits_on() {
    let paths = [PathBuf::from("/data/store"), PathBuf::from("/data/store")];
    let space = SpaceReader::new(50);

    let volumes = volumes_holding(
        &paths,
        first_component,
        |path| space.read(path),
        &mut [false; 2],
    );

    assert_eq!(stores_by_volume(&volumes), vec![paths.to_vec()]);
}

/// On Linux the volume is named by the path it was read at, never by a mount
/// point found through the directories above it, which can lie on other
/// volumes.
#[cfg(all(target_family = "unix", not(target_os = "macos")))]
#[test]
fn a_volume_is_named_by_the_store_path_it_was_read_at() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-name-");
    let paths = [dir.child("store")];
    std::fs::create_dir(&paths[0]).expect("create store directory");

    let volumes = volumes_holding(
        &paths,
        lore_io::clone::volume_key_of,
        |_| Ok(capacity(50)),
        &mut [false],
    );

    assert_eq!(volume_name_of(&volumes[0]), paths[0]);
}

/// A store not created yet is read at its deepest existing ancestor.
#[test]
fn a_store_not_created_yet_is_read_at_its_deepest_existing_ancestor() {
    let dir = lore_base::test_util::TempDir::new("local-store-monitor-unborn-");
    let paths = [dir.child("store").join("immutable")];
    let space = SpaceReader::new(50);

    let volumes = volumes_holding(
        &paths,
        lore_io::clone::volume_key_of,
        |path| space.read(path),
        &mut [false],
    );

    assert_eq!(space.paths_read(), vec![dir.path().to_path_buf()]);
    assert_eq!(stores_by_volume(&volumes), vec![paths.to_vec()]);
}

#[test]
fn a_store_whose_volume_has_no_key_lands_on_no_volume() {
    let paths = [PathBuf::from("/srv/lore")];
    let space = SpaceReader::new(50);
    let mut warned = [false];

    let volumes = volumes_holding(
        &paths,
        |_| -> io::Result<u64> { Err(io::ErrorKind::NotFound.into()) },
        |path| space.read(path),
        &mut warned,
    );

    assert!(volumes.is_empty());
    assert!(space.paths_read().is_empty());
    assert_eq!(warned, [true]);
}

/// Only a missing path falls back to an ancestor: a store its volume refuses
/// to answer for, such as a dead mount, is not read on its parent's volume.
#[test]
fn an_unreadable_store_is_not_read_at_its_ancestor() {
    let paths = [PathBuf::from("/srv/lore")];
    let space = SpaceReader::new(50);
    let mut warned = [false];

    let volumes = volumes_holding(
        &paths,
        |path| {
            if path == paths[0] {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(0u64)
            }
        },
        |path| space.read(path),
        &mut warned,
    );

    assert!(volumes.is_empty());
    assert!(space.paths_read().is_empty());
    assert_eq!(warned, [true]);
}

/// A missing store whose ancestor fails otherwise, such as one on a dead
/// mount, stops the walk there: no volume further up is read.
#[test]
fn a_missing_store_under_an_unreadable_ancestor_is_not_read_further_up() {
    let paths = [PathBuf::from("/srv/lore/store")];
    let keys_read = RefCell::new(Vec::new());
    let space = SpaceReader::new(50);
    let mut warned = [false];

    let volumes = volumes_holding(
        &paths,
        |path| {
            keys_read.borrow_mut().push(path.to_path_buf());
            match path.to_str() {
                Some("/srv/lore/store") => Err(io::ErrorKind::NotFound.into()),
                Some("/srv/lore") => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Ok(0u64),
            }
        },
        |path| space.read(path),
        &mut warned,
    );

    assert!(volumes.is_empty());
    assert!(space.paths_read().is_empty());
    assert_eq!(
        keys_read.into_inner(),
        vec![PathBuf::from("/srv/lore/store"), PathBuf::from("/srv/lore")]
    );
    assert_eq!(warned, [true]);
}

/// The error of a missing store whose ancestor fails otherwise is that of the
/// store itself.
#[test]
fn a_missing_store_under_an_unreadable_ancestor_fails_as_missing() {
    let error = volume_key_at(Path::new("/srv/lore/store"), |path| {
        if path == Path::new("/srv/lore/store") {
            Err::<u64, _>(io::ErrorKind::NotFound.into())
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    })
    .expect_err("no key is read");

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn a_store_whose_free_space_cannot_be_read_lands_on_no_volume() {
    let paths = [PathBuf::from("/srv/lore")];
    let mut warned = [false];

    let volumes = volumes_holding(
        &paths,
        first_component,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
        &mut warned,
    );

    assert!(volumes.is_empty());
    assert_eq!(warned, [true]);
}

/// The flag holds the warning back for as long as the condition lasts, and
/// a reading releases it so the next spell is reported afresh.
#[test]
fn an_unreadable_path_warns_once_per_spell() {
    let paths = [PathBuf::from("/srv/lore")];
    let readable = Cell::new(false);
    let mut warned = [false];
    let check = |warned: &mut [bool]| {
        volumes_holding(
            &paths,
            first_component,
            |_| {
                if readable.get() {
                    Ok(capacity(50))
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            },
            warned,
        )
        .len()
    };

    assert_eq!(check(&mut warned), 0);
    assert_eq!(warned, [true]);

    assert_eq!(check(&mut warned), 0);
    assert_eq!(warned, [true]);

    readable.set(true);
    assert_eq!(check(&mut warned), 1);
    assert_eq!(warned, [false]);

    readable.set(false);
    assert_eq!(check(&mut warned), 0);
    assert_eq!(warned, [true]);
}

mod publish_free_space {
    use std::sync::Arc;

    use lore_revision::store::composite::FreeSpace;

    use super::*;

    /// Volumes as a check builds them, from `paths` and the free space of the
    /// volume each first component names in `space`.
    fn checked<'a>(paths: &'a [PathBuf], space: &[(&str, u64)]) -> Volumes<'a, String> {
        volumes_holding(
            paths,
            first_component,
            |path| {
                let key = first_component(path)?;
                space
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, bytes)| capacity(*bytes))
                    .ok_or_else(|| io::ErrorKind::NotFound.into())
            },
            &mut vec![false; paths.len()],
        )
    }

    #[test]
    fn a_reading_takes_the_free_space_of_the_volume_holding_its_path() {
        let paths = [PathBuf::from("/srv/urc"), PathBuf::from("/var/lore")];
        let volumes = checked(&paths, &[("srv", 64), ("var", 512)]);
        let srv = Arc::new(FreeSpace::default());
        let var = Arc::new(FreeSpace::default());

        publish_free_space(
            &volumes,
            &[
                (PathBuf::from("/srv/urc"), srv.clone()),
                (PathBuf::from("/var/lore"), var.clone()),
            ],
        );

        assert_eq!(srv.bytes(), Some(64));
        assert_eq!(var.bytes(), Some(512));
    }

    #[test]
    fn a_reading_whose_path_no_volume_holds_is_cleared() {
        let paths = [PathBuf::from("/srv/urc")];
        let volumes = checked(&paths, &[("srv", 64)]);
        let elsewhere = Arc::new(FreeSpace::default());
        elsewhere.record(1024);

        publish_free_space(&volumes, &[(PathBuf::from("/var/lore"), elsewhere.clone())]);

        assert_eq!(elsewhere.bytes(), None);
    }

    /// Two stores on one volume that see different total sizes, as under a
    /// directory quota, are reported and published apart, each with its own
    /// free space.
    #[test]
    fn stores_on_one_volume_under_different_quotas_are_published_apart() {
        let paths = [PathBuf::from("/data/mutable"), PathBuf::from("/data/cache")];
        let volumes = volumes_holding(
            &paths,
            first_component,
            |path| {
                Ok(if path == paths[0] {
                    Capacity {
                        available: 64,
                        total: 1024,
                    }
                } else {
                    capacity(4096)
                })
            },
            &mut [false; 2],
        );
        let mutable = Arc::new(FreeSpace::default());
        let cache = Arc::new(FreeSpace::default());

        publish_free_space(
            &volumes,
            &[
                (paths[0].clone(), mutable.clone()),
                (paths[1].clone(), cache.clone()),
            ],
        );

        assert_eq!(
            stores_by_volume(&volumes),
            vec![vec![paths[0].clone()], vec![paths[1].clone()]]
        );
        assert_eq!(mutable.bytes(), Some(64));
        assert_eq!(cache.bytes(), Some(4096));
    }

    /// Two stores on one volume of one total size that read different free
    /// space, as when a write lands between the readings, are reported
    /// together with the lesser, read at the path that read it, and published
    /// each with its own.
    #[test]
    fn stores_on_one_volume_reading_moving_free_space_are_reported_together() {
        let paths = [PathBuf::from("/data/mutable"), PathBuf::from("/data/cache")];
        let volumes = volumes_holding(
            &paths,
            first_component,
            |path| Ok(capacity(if path == paths[0] { 4096 } else { 4000 })),
            &mut [false; 2],
        );
        let mutable = Arc::new(FreeSpace::default());
        let cache = Arc::new(FreeSpace::default());

        publish_free_space(
            &volumes,
            &[
                (paths[0].clone(), mutable.clone()),
                (paths[1].clone(), cache.clone()),
            ],
        );

        assert_eq!(stores_by_volume(&volumes), vec![paths.to_vec()]);
        assert_eq!(volumes[0].available_bytes, 4000);
        assert_eq!(volumes[0].read_at, paths[1].as_path());
        assert_eq!(mutable.bytes(), Some(4096));
        assert_eq!(cache.bytes(), Some(4000));
    }
}
