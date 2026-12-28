// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! TOML configuration files that survive an interrupted write.
//!
//! Lore keeps these: the global config, the repository config, the layer set, the shared-store
//! config, and the four files of the external root, which it saves strictly. None of them is
//! stored in a revision, pushed, or cloned, so each is the only record of what it holds and a lost
//! one cannot be recovered by syncing. They share one implementation rather than one per owner so
//! that the two rules that keep them recoverable — a write that cannot truncate the target, and
//! absent being the only thing that means defaults — are decided here once instead of drifting
//! apart per call site.

use std::path::Path;
use std::path::PathBuf;

use lore_base::fs::lock::FSLock;
use lore_error_set::HasAll;
use lore_error_set::prelude::*;
use serde::Deserialize;
use serde::Serialize;

#[error_set]
pub enum LoadError {}

#[error_set]
pub enum SaveError {}

/// Path [`save`] writes before renaming it over `path`.
///
/// A failed save leaves this file behind, so a partially written configuration stays recoverable.
/// The name is derived from the target rather than randomized so that a later load can find it
/// and name it — see [`recovery_hint`]. That is only safe while writers of a given config are
/// serialized: the repository flock covers the repository and layer configs, and `<path>.lock`
/// covers the global config. The shared-store config is written without one, so two processes
/// creating or migrating the same shared store can still race on its temporary.
#[lore_macro::test_pub]
fn temp_path(path: &Path) -> PathBuf {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    PathBuf::from(temp)
}

/// Suffix naming the temporary file when one is present, for appending to a load error.
///
/// Probed synchronously rather than through the I/O engine: this runs only while building an
/// error that is about to abort the command, so the one stat is not worth a dispatch, and
/// [`load_blocking`] needs a synchronous probe regardless.
fn recovery_hint(path: &Path) -> String {
    let temp_path = temp_path(path);
    if temp_path.is_file() {
        format!(
            ", an interrupted save left {} which may hold a recoverable copy",
            temp_path.display()
        )
    } else {
        String::new()
    }
}

fn read_error(path: &Path, err: &std::io::Error) -> LoadError {
    LoadError::internal(format!(
        "failed to read config {}: {err}{}",
        path.display(),
        recovery_hint(path)
    ))
}

/// Decodes and parses a config body, naming the file and any recoverable temporary on failure.
fn parse<ConfigType: Default + Serialize + for<'a> Deserialize<'a>>(
    bytes: &[u8],
    path: &Path,
) -> Result<ConfigType, LoadError> {
    let Ok(config) = std::str::from_utf8(bytes) else {
        return Err(LoadError::internal(format!(
            "config {} is not valid UTF-8{}",
            path.display(),
            recovery_hint(path)
        )));
    };
    toml::from_str(config).map_err(|err| {
        LoadError::internal(format!(
            "failed to parse config {}: {err}{}",
            path.display(),
            recovery_hint(path)
        ))
    })
}

/// Reads a TOML configuration, defaulting when the file is absent.
///
/// Absent is the only case that means defaults. A file that is present but unreadable, or
/// unreadable as text or TOML, is an error, since an empty string parses as empty TOML and would
/// otherwise hand back a default configuration indistinguishable from a deliberate one — which
/// the next [`save`] would then write back, making the loss permanent.
pub async fn load<ConfigType: Default + Serialize + for<'a> Deserialize<'a>>(
    path: impl AsRef<Path>,
) -> Result<ConfigType, LoadError> {
    let path = path.as_ref();
    match lore_io::IoDriver::global().read_file_bytes(path).await {
        Ok(bytes) => parse(bytes.as_ref(), path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ConfigType::default()),
        Err(err) => Err(read_error(path, &err)),
    }
}

/// Synchronous twin of [`load`], for callers that read a config before the runtime is doing
/// anything else.
///
/// The repository config is read on the startup path of every command, where a tiny file is
/// cheaper to read inline than to hand to the I/O engine: the dispatch costs a thread hop and
/// can queue behind store flush tasks still in flight from the previous command. It defaults and
/// errors on exactly the same cases as [`load`], so the two cannot drift.
pub fn load_blocking<ConfigType: Default + Serialize + for<'a> Deserialize<'a>>(
    path: impl AsRef<Path>,
) -> Result<ConfigType, LoadError> {
    let path = path.as_ref();
    match std::fs::read(path) {
        Ok(bytes) => parse(&bytes, path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ConfigType::default()),
        Err(err) => Err(read_error(path, &err)),
    }
}

/// [`load`] holding an exclusive lock on `path`, for a read the caller intends to write back.
///
/// The lock is a `<path>.lock` sibling, so it is unaffected by [`save`] replacing the config's
/// directory entry.
pub async fn load_with_lock<ConfigType: Default + Serialize + for<'a> Deserialize<'a>>(
    path: impl AsRef<Path>,
) -> Result<(ConfigType, FSLock), LoadError> {
    let path = path.as_ref();
    let lock = FSLock::acquire_file_lock(path, true).await.map_err(|err| {
        LoadError::internal(format!("failed to lock config {}: {err}", path.display()))
    })?;
    let config = load(path).await?;
    Ok((config, lock))
}

/// Writes a TOML configuration so a reader sees either the previous contents or the new ones.
///
/// The body lands in a temporary file that is flushed so it reaches the disk before it is renamed
/// over the target ([`lore_io::IoDriver::write_file_bytes_before_rename`]), so neither an
/// interrupted save nor a power loss can truncate the target. The save may be lost to a power
/// loss once it returns: [`save_strict`] keeps it. `std::fs::rename` replaces an
/// existing destination on every supported platform, Windows included, where it maps to
/// `MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`.
///
/// Every failure names the file it was working on and says which of the two holds the good
/// copy, because that is the message a user gets when a save goes wrong — a load error, where
/// [`recovery_hint`] would say the same thing, no longer happens for an interrupted save now
/// that the target is never truncated.
pub async fn save<ConfigType: Serialize>(
    config: &ConfigType,
    path: impl AsRef<Path>,
) -> Result<(), SaveError> {
    let path = path.as_ref();
    let body = toml_body(config, path)?;
    let temp_path = temp_path(path);

    lore_io::IoDriver::global()
        .write_file_bytes_before_rename(&temp_path, body)
        .await
        .map_err(|err| write_error(&temp_path, path, &err))?;

    lore_io::IoDriver::global()
        .rename(&temp_path, path)
        .await
        .map_err(|err| {
            SaveError::internal(format!(
                "failed to rename {} onto {}: {err}, the new configuration is in the temporary file",
                temp_path.display(),
                path.display()
            ))
        })?;

    Ok(())
}

/// [`save`] for a config that must survive a power loss once the save returns: the flushed
/// temporary file is renamed over the target with [`lore_io::rename::rename_durable`], whose
/// failure to flush the directory fails the save. On macOS the temporary file is flushed with
/// `F_BARRIERFSYNC`, which orders its data before the rename, and the directory with
/// `F_FULLFSYNC`, which empties the drive's cache, so the data is on disk with the rename.
pub async fn save_strict<ConfigType: Serialize>(
    config: &ConfigType,
    path: impl AsRef<Path>,
) -> Result<(), SaveError> {
    let path = path.as_ref();
    let body = toml_body(config, path)?;
    let temp_path = temp_path(path);

    lore_io::IoDriver::global()
        .write_file_bytes_before_rename(&temp_path, body)
        .await
        .map_err(|err| write_error(&temp_path, path, &err))?;

    let (from, to) = (temp_path.clone(), path.to_path_buf());
    lore_base::lore_spawn_blocking!(move || lore_io::rename::rename_durable(&from, &to))
        .await
        .unwrap_or_else(|err| Err(std::io::Error::other(err)))
        .map_err(|err| {
            SaveError::internal(format!(
                "failed to rename {} onto {} and flush their directory: {err}, the new \
                 configuration is in one of the two",
                temp_path.display(),
                path.display()
            ))
        })
}

/// `config` as the TOML body of the config file `path`.
fn toml_body<ConfigType: Serialize>(
    config: &ConfigType,
    path: &Path,
) -> Result<bytes::Bytes, SaveError> {
    toml::to_string_pretty(config)
        .map(bytes::Bytes::from)
        .map_err(|err| {
            SaveError::internal(format!(
                "failed to format config {} as TOML: {err}",
                path.display()
            ))
        })
}

/// The error of a failed write of `temp_path`, the temporary file of the config file `path`.
fn write_error(temp_path: &Path, path: &Path, err: &std::io::Error) -> SaveError {
    SaveError::internal(format!(
        "failed to write config {}: {err}, {} is unchanged",
        temp_path.display(),
        path.display()
    ))
}

#[allow(async_fn_in_trait)]
pub trait SaveableConfig: Serialize + for<'a> Deserialize<'a> + Default + Clone {
    type ErrorType: ErrorSet
        + HasAll<<LoadError as ErrorSet>::Variants>
        + HasAll<<SaveError as ErrorSet>::Variants>;

    fn file_location() -> Result<PathBuf, Self::ErrorType>;

    fn modify_on_load(self) -> Result<Self, Self::ErrorType> {
        Ok(self)
    }

    async fn load() -> Result<Self, Self::ErrorType> {
        Self::load_from_path(&Self::file_location()?).await
    }
    async fn load_from_path(path: &Path) -> Result<Self, Self::ErrorType> {
        let config: Self = load(path)
            .await
            .forward::<Self::ErrorType>("Loading global config")?;
        config.modify_on_load()
    }

    fn load_blocking() -> Result<Self, Self::ErrorType> {
        Self::load_from_path_blocking(&Self::file_location()?)
    }
    fn load_from_path_blocking(path: &Path) -> Result<Self, Self::ErrorType> {
        let config: Self =
            load_blocking(path).forward::<Self::ErrorType>("Loading global config")?;
        config.modify_on_load()
    }

    async fn load_locked() -> Result<(Self, FSLock), Self::ErrorType> {
        Self::load_locked_from_path(&Self::file_location()?).await
    }
    async fn load_locked_from_path(path: &Path) -> Result<(Self, FSLock), Self::ErrorType> {
        let (config, lock) = load_with_lock::<Self>(path)
            .await
            .forward::<Self::ErrorType>("Loading global config")?;
        Ok((config.modify_on_load()?, lock))
    }

    async fn save(&self, lock: FSLock) -> Result<(), Self::ErrorType> {
        self.save_at_path(lock, &Self::file_location()?).await
    }
    async fn save_at_path(&self, lock: FSLock, path: &Path) -> Result<(), Self::ErrorType> {
        let result = save(self, path).await;
        drop(lock);
        result.forward::<Self::ErrorType>("saving global config")
    }
}
