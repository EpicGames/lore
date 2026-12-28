// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Scratch space for tests that move the external root: a directory outside any Lore working tree,
//! which the process trusts as local and as the user's own, whatever its file system and its
//! access.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// The name of the scratch directory made beside the outermost Lore working tree that holds the
/// build's temp directory.
const BESIDE_TREE: &str = "lore-test-scratch";

/// The start of the name of the directory [`verified_scratch_base`] makes for this process, which
/// ends in the process ID.
const BASE_PREFIX: &str = "lore-verified-scratch-";

/// The directories [`trust_scratch`] names, each as given and as resolved.
static TRUSTED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Whether [`TRUSTED`] holds a path, read without its lock.
static ANY_TRUSTED: AtomicBool = AtomicBool::new(false);

/// The directories [`verified_scratch_base`] made, removed once empty as the process exits, in the
/// order they are listed.
#[cfg(target_family = "unix")]
static MADE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The directory a test makes its scratch directories in where it moves the external root: one of
/// this process's own, in the first of the system temp directory, then `fallback`, the build's own
/// temp directory, then a directory beside the outermost working tree that holds `fallback`, in
/// that tree's parent, that lies outside every Lore working tree. The process trusts it from then
/// on ([`trust_scratch`]), so a test of a check it passes uses a path outside it. On Unix the
/// directories it makes are removed once empty as the process exits. Panics, naming each
/// candidate and why it was refused, where none qualifies.
pub fn verified_scratch_base(fallback: &Path) -> PathBuf {
    let mut refused = Vec::new();
    let beside = outermost_tree(fallback)
        .and_then(|tree| tree.parent().map(|parent| parent.join(BESIDE_TREE)));
    let candidates = [
        Some(std::env::temp_dir()),
        Some(fallback.to_path_buf()),
        beside,
    ];
    for (index, candidate) in candidates.into_iter().flatten().enumerate() {
        match base_in(&candidate) {
            Ok(base) => {
                remove_at_exit(&base);
                if index == 2 {
                    remove_at_exit(&candidate);
                }
                trust_scratch(&base);
                return base;
            }
            Err(why) => refused.push(format!("{} ({why})", candidate.display())),
        }
    }
    panic!(
        "no scratch directory can be made outside any Lore working tree: {}",
        refused.join(", ")
    );
}

/// Makes a link at `link` to the directory `target`: a symbolic link on Unix, and on Windows a
/// junction, which needs no privilege. Panics where it can't, as a test's setup does.
pub fn link_directory(target: &Path, link: &Path) {
    #[cfg(target_family = "unix")]
    std::os::unix::fs::symlink(target, link).expect("make the link");
    #[cfg(target_family = "windows")]
    crate::junction::create_junction(target, link).expect("make the junction");
}

/// Trusts every path at or below `path` from now on, in this process: it reads as local whatever
/// its file system ([`crate::clone::locality_of`]), and as the user's own, whatever its owner and
/// access, to the checks that ask [`is_trusted_scratch`]. `path` is taken both as given and as
/// resolved, so both spellings are trusted.
pub fn trust_scratch(path: &Path) {
    let mut trusted = TRUSTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    trusted.push(path.to_path_buf());
    if let Ok(resolved) = std::fs::canonicalize(path) {
        trusted.push(resolved);
    }
    ANY_TRUSTED.store(true, Ordering::Release);
}

/// Whether `path` is at or below a path [`trust_scratch`] names; `false` at once where it names
/// none.
pub fn is_trusted_scratch(path: &Path) -> bool {
    ANY_TRUSTED.load(Ordering::Relaxed)
        && TRUSTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|trusted| path.starts_with(trusted))
}

/// The directory of this process's own in `candidate`, made with `candidate` where they are
/// missing, or why it can't be: the working tree `candidate` lies in, or the failure to make it.
fn base_in(candidate: &Path) -> Result<PathBuf, String> {
    if let Some(tree) = outermost_tree(candidate) {
        return Err(format!(
            "inside the Lore working tree at {}",
            tree.display()
        ));
    }
    let base = candidate.join(format!("{BASE_PREFIX}{}", std::process::id()));
    std::fs::create_dir_all(&base).map_err(|err| err.to_string())?;
    Ok(base)
}

/// The outermost directory at or above `path` that holds a `.lore` directory, if any.
fn outermost_tree(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .filter(|ancestor| ancestor.join(".lore").is_dir())
        .last()
        .map(Path::to_path_buf)
}

/// Removes `made`, once empty, as the process exits, after the directories listed before it.
#[cfg(target_family = "unix")]
fn remove_at_exit(made: &Path) {
    extern "C" fn remove() {
        let made = MADE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for dir in made.iter() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    static REGISTER: std::sync::Once = std::sync::Once::new();
    MADE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(made.to_path_buf());
    REGISTER.call_once(|| {
        // SAFETY: `remove` is an `extern "C"` function that takes nothing, as `atexit` asks.
        unsafe { libc::atexit(remove) };
    });
}

/// Leaves `made` in place: only Unix removes it as the process exits.
#[cfg(not(target_family = "unix"))]
fn remove_at_exit(_made: &Path) {}
