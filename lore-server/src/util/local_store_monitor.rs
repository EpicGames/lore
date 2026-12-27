// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use lore_base::lore_spawn;
use lore_io::clone::Capacity;
use lore_io::clone::VolumeKey;
use lore_revision::store::composite::FreeSpace;
use smallvec::SmallVec;
use tokio::time::MissedTickBehavior;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::settings::LocalStoreMonitorSettings;

/// Returns true when `path` starts with every component of `root`.
///
/// Compares whole components, so `/variable` does not start with `/var`, and
/// ignores ASCII case, so a case-insensitive volume given a differently cased
/// path still matches. A path a case-sensitive volume holds apart from its root
/// matches all the same, which costs a needless warning that the path is
/// temporary and never a missed one. A root with no components matches
/// nothing, so an empty temporary root does not claim every path.
#[lore_macro::test_pub]
fn starts_with_components(path: &Path, root: &Path) -> bool {
    if root.as_os_str().is_empty() {
        return false;
    }

    let mut path_components = path.components();

    for root_component in root.components() {
        let Some(component) = path_components.next() else {
            return false;
        };

        if !component
            .as_os_str()
            .eq_ignore_ascii_case(root_component.as_os_str())
        {
            return false;
        }
    }

    true
}

/// `path` with a Windows verbatim prefix replaced by the plain spelling.
///
/// Canonicalization and the volume root return `\\?\C:\dir` and
/// `\\?\UNC\server\share`, where the configuration, the temporary directory and
/// a log message carry `C:\dir` and `\\server\share`. A verbatim volume name has
/// no plain spelling and is left as it stands.
#[lore_macro::test_pub]
fn plain_prefix(path: PathBuf) -> PathBuf {
    let plain = path.to_str().and_then(|text| {
        let rest = text.strip_prefix(r"\\?\")?;

        if let Some(share) = rest.strip_prefix(r"UNC\") {
            return Some(format!(r"\\{share}"));
        }

        let spelling = rest.as_bytes();

        (spelling.first().is_some_and(u8::is_ascii_alphabetic) && spelling.get(1) == Some(&b':'))
            .then(|| rest.to_owned())
    });

    plain.map_or(path, PathBuf::from)
}

/// `path` resolved against the filesystem, spelled as the configuration is.
#[lore_macro::test_pub]
fn real_location(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().map(plain_prefix)
}

/// `path` with its deepest existing ancestor resolved and the remainder kept.
///
/// Settles `..` and symlinks the way the filesystem does, which no lexical pass
/// can: `/srv/../tmp` is `/tmp` only while `/srv` is not a symlink. The ancestor
/// resolves before the path itself exists, which is when a store is classified.
#[lore_macro::test_pub]
fn resolved_location(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        let Some(real) = real_location(ancestor) else {
            continue;
        };

        return real.join(path.strip_prefix(ancestor).unwrap_or(Path::new("")));
    }

    path.to_path_buf()
}

/// Each path alongside its real location, where the two differ.
///
/// A path that does not exist cannot be resolved, so a symlinked directory is
/// matched in both forms.
#[lore_macro::test_pub]
fn with_real_locations(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut resolved = Vec::new();

    for path in paths {
        if let Some(real) = real_location(&path) {
            resolved.push(real);
        }
        resolved.push(path);
    }

    resolved.sort();
    resolved.dedup();
    resolved
}

/// The directories this platform hands out for temporary files.
///
/// On macOS the system temporary directory is a per-user path under
/// `/var/folders`, so the conventional Unix roots are carried too, each in both
/// forms because they are symlinks into `/private` there. Resolved once; they
/// do not move under a running server.
#[lore_macro::test_pub]
fn temporary_roots() -> &'static [PathBuf] {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();

    ROOTS.get_or_init(|| {
        with_real_locations([
            std::env::temp_dir(),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
        ])
    })
}

/// Returns true when `path` sits inside any of `roots`.
#[lore_macro::test_pub]
fn is_under_any(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| starts_with_components(path, root))
}

/// Returns true when `path` is a temporary location that does not survive a reboot.
pub fn is_temporary_path(path: &Path) -> bool {
    is_under_any(&resolved_location(path), temporary_roots())
}

/// A local store and the free space read at its path.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StoreReading<'a> {
    path: &'a Path,
    available_bytes: u64,
}

/// A volume, as seen through the paths of the local stores on it that see the
/// same total size, and read at the path of the one that read the least free
/// space.
///
/// A directory or project quota sets the total a path sees, so stores under
/// quotas of different limits form volumes of their own. On a file system of
/// a fixed size, writes in between two readings move only the free space.
#[lore_macro::test_pub]
struct Volume<'a, K> {
    key: K,
    total_bytes: u64,
    #[cfg_attr(
        target_family = "windows",
        allow(dead_code, reason = "Windows names a volume by its key")
    )]
    read_at: &'a Path,
    available_bytes: u64,
    stores: SmallVec<[StoreReading<'a>; STORES_PER_CHECK]>,
}

/// Local store paths a server configures, past which the check spills onto the
/// heap.
const STORES_PER_CHECK: usize = 4;

/// The volumes one check found, and the stores on each.
#[lore_macro::test_pub]
type Volumes<'a, K> = SmallVec<[Volume<'a, K>; STORES_PER_CHECK]>;

/// The stores' paths, comma-separated, formatted only where the message is
/// emitted.
#[lore_macro::test_pub]
struct PathList<'a>(&'a [StoreReading<'a>]);

impl std::fmt::Display for PathList<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, store) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }

            write!(formatter, "{}", store.path.display())?;
        }

        Ok(())
    }
}

/// The key of the volume holding `path`, and the path it was read at: `path`
/// itself, or its deepest existing ancestor while `path` does not exist yet.
///
/// Only a path that is not found falls back to an ancestor, and the walk stops
/// at the first ancestor that fails otherwise, so a path its volume refuses to
/// answer for, such as one on a dead mount, is never read on another volume.
/// The error is that of reading `path` itself.
#[lore_macro::test_pub]
fn volume_key_at<K>(
    path: &Path,
    key_of: impl Fn(&Path) -> io::Result<K>,
) -> io::Result<(K, &Path)> {
    let error = match key_of(path) {
        Ok(key) => return Ok((key, path)),
        Err(error) => error,
    };

    if error.kind() != io::ErrorKind::NotFound {
        return Err(error);
    }

    for ancestor in path.ancestors().skip(1) {
        match key_of(ancestor) {
            Ok(key) => return Ok((key, ancestor)),
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }

    Err(error)
}

/// Records `store`, whose capacity is read at `read_at`, on the volume `key`
/// names as seen through paths of the same total size.
///
/// The volume is read at the path of the store that read the least free
/// space, and `available_bytes` is that free space.
#[lore_macro::test_pub]
fn add_store_to_volume<'a, K: PartialEq>(
    volumes: &mut Volumes<'a, K>,
    key: K,
    read_at: &'a Path,
    store: &'a Path,
    capacity_of: impl Fn(&Path) -> io::Result<Capacity>,
) -> io::Result<()> {
    let capacity = capacity_of(read_at)?;
    let reading = StoreReading {
        path: store,
        available_bytes: capacity.available,
    };

    if let Some(volume) = volumes
        .iter_mut()
        .find(|volume| volume.key == key && volume.total_bytes == capacity.total)
    {
        if capacity.available < volume.available_bytes {
            volume.available_bytes = capacity.available;
            volume.read_at = read_at;
        }
        volume.stores.push(reading);
        return Ok(());
    }

    volumes.push(Volume {
        key,
        total_bytes: capacity.total,
        read_at,
        available_bytes: capacity.available,
        stores: SmallVec::from_slice(&[reading]),
    });

    Ok(())
}

/// The name of the volume holding `volume.read_at`, read from that path alone:
/// where `statfs` says it is mounted, or `read_at` itself when that cannot be
/// read. Read only for a message that is logged, never for the check.
#[cfg(target_os = "macos")]
#[lore_macro::test_pub]
fn volume_name_of<K>(volume: &Volume<'_, K>) -> PathBuf {
    lore_io::clone::volume_of(volume.read_at)
        .map_or_else(|_| volume.read_at.to_path_buf(), |found| found.mount_point)
}

/// The name of the volume holding `volume.read_at`: `read_at` itself, a store
/// path or its ancestor. Finding where the volume is mounted would read the
/// mount table or the directories above it, which can lie on other volumes.
#[cfg(all(target_family = "unix", not(target_os = "macos")))]
#[lore_macro::test_pub]
fn volume_name_of<K>(volume: &Volume<'_, K>) -> PathBuf {
    volume.read_at.to_path_buf()
}

/// The name of the volume: its root, which is its key, in its plain spelling.
#[cfg(target_family = "windows")]
fn volume_name_of(volume: &Volume<'_, VolumeKey>) -> PathBuf {
    plain_prefix(volume.key.clone())
}

/// Warns when the least free space read on a volume is below the threshold.
fn report_volume(volume: &Volume<'_, VolumeKey>, threshold_bytes: u64) {
    if volume.available_bytes >= threshold_bytes {
        debug!(
            volume = %volume_name_of(volume).display(),
            available_bytes = volume.available_bytes,
            "Local store disk space checked",
        );

        return;
    }

    let name = volume_name_of(volume);

    warn!(
        volume = %name.display(),
        stores = %PathList(&volume.stores),
        available_bytes = volume.available_bytes,
        threshold_bytes,
        "The volume holding {} is running out of disk space. Free space has fallen to {} \
         bytes, below the configured threshold of {} bytes. Local stores held there: {}. Free \
         space or move the stores to a larger volume.",
        name.display(),
        volume.available_bytes,
        threshold_bytes,
        PathList(&volume.stores),
    );
}

/// The volumes holding `paths`, warning once per path whose volume cannot be
/// read.
///
/// `key_of` names the volume holding a path and `capacity_of` reads its free
/// space and total size, each from that path alone, or from its deepest
/// existing ancestor while it does not exist, so no other volume is read.
/// Stores on one volume that see the same total size are reported together.
///
/// An unreadable path warns rather than passing quietly, so a monitor taking no
/// reading is not mistaken for one reporting all clear. It warns once per spell,
/// `warned_unreadable` holding one flag per entry in `paths`, so a path that
/// stays unreadable is reported once and a path that comes back and goes again
/// is reported anew. A lost reading never stops the remaining paths from being
/// checked.
#[lore_macro::test_pub]
fn volumes_holding<'a, K: PartialEq>(
    paths: &'a [PathBuf],
    key_of: impl Fn(&Path) -> io::Result<K>,
    capacity_of: impl Fn(&Path) -> io::Result<Capacity>,
    warned_unreadable: &mut [bool],
) -> Volumes<'a, K> {
    let mut volumes = Volumes::new();

    for (path, warned) in paths.iter().zip(warned_unreadable.iter_mut()) {
        let added = volume_key_at(path, &key_of).and_then(|(key, read_at)| {
            add_store_to_volume(&mut volumes, key, read_at, path, &capacity_of)
        });

        match added {
            Ok(()) => *warned = false,
            Err(error) if !*warned => {
                *warned = true;
                warn!(
                    path = %path.display(),
                    %error,
                    "Cannot check the disk space available to the local store at {}: {}. Free \
                     space is going unmonitored.",
                    path.display(),
                    error,
                );
            }
            Err(_) => {}
        }
    }

    volumes
}

/// Records in each reading the free space read at its path, and clears a
/// reading whose path no volume holds.
#[lore_macro::test_pub]
fn publish_free_space<K>(volumes: &Volumes<'_, K>, published: &[(PathBuf, Arc<FreeSpace>)]) {
    for (path, free_space) in published {
        match volumes
            .iter()
            .flat_map(|volume| &volume.stores)
            .find(|store| store.path == path.as_path())
        {
            Some(store) => free_space.record(store.available_bytes),
            None => free_space.clear(),
        }
    }
}

/// Warns for every volume below the threshold, and publishes what it read.
///
/// Reads only the volumes holding `paths`, each from a store path or its
/// deepest existing ancestor, never the list of mounted volumes, so a volume
/// elsewhere on the host that stops answering cannot stall the check.
fn check_available_space(
    paths: &[PathBuf],
    published: &[(PathBuf, Arc<FreeSpace>)],
    threshold_bytes: u64,
    warned_unreadable: &mut [bool],
) {
    let volumes = volumes_holding(
        paths,
        lore_io::clone::volume_key_of,
        lore_io::clone::capacity_of,
        warned_unreadable,
    );

    for volume in &volumes {
        report_volume(volume, threshold_bytes);
    }
    publish_free_space(&volumes, published);
}

/// Starts periodic monitoring of the disk space available to the local stores.
///
/// The first tick fires immediately, so a server starting on a full volume says
/// so at once. Duplicate paths are collapsed, stores on one volume that see
/// the same total size are warned about once, and a `check_interval_seconds`
/// of zero turns monitoring off.
///
/// Each check records the free space read at each path of `published` in its
/// reading. A reading stays empty while monitoring is off, and for a path not
/// among `paths`.
pub fn start_local_store_monitor(
    mut paths: Vec<PathBuf>,
    published: Vec<(PathBuf, Arc<FreeSpace>)>,
    settings: &LocalStoreMonitorSettings,
) {
    paths.sort();
    paths.dedup();

    if paths.is_empty() {
        return;
    }

    if settings.check_interval_seconds == 0 {
        info!("Local store disk space monitoring is disabled by configuration");
        return;
    }

    let threshold_bytes = settings.low_space_threshold_bytes;
    let interval = Duration::from_secs(settings.check_interval_seconds);

    lore_spawn!(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut warned_unreadable = vec![false; paths.len()];

        loop {
            ticker.tick().await;
            check_available_space(&paths, &published, threshold_bytes, &mut warned_unreadable);
        }
    });
}
