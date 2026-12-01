// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::errors::*;
use crate::event;
use crate::fs::filesystem_provider::FileInfo;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::set_file_to_node;
use crate::fs::filesystem_provider::with_write_operation;
use crate::immutable;
use crate::interface::LoreString;
use crate::lore::Address;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::node::NodeFileMode;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::revision;
use crate::runtime::check_cancelled;
use crate::state;
use crate::util;
use crate::util::path::RelativePath;
use crate::util::path::is_path_inside_repository;
use crate::util::path::repository_relative_path;

/// Data for the event emitted when file content is written to a destination.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileWriteEventData {
    /// Path that was written.
    pub path: LoreString,
}

#[error_set]
pub enum WriteError {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    InvalidPath,
    InvalidAddress,
    RevisionNotFound,
    FileNotFound,
    WriteRequired,
    AddressNotFound,
    Disconnected,
    InvalidNodeHierarchy,
    LinkNotFound,
    Maintenance,
    NodeNotFound,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotFound,
    NotSupported,
    Oversized,
    PayloadNotFound,
    SlowDown,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    IdenticalMetadata,
    LayerNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotALayer,
    NotALink,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

#[derive(Clone, Debug)]
pub struct WriteFileOptions {
    /// Optional revision signature
    pub revision: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WriteAddressOptions {}

/// Per the `lore-revision/clippy.toml` disallow-list policy, repository-level
/// filesystem writes must hold a `RepositoryWriteToken`. The output
/// destination of `write_{file,address}` is the only thing they mutate, so
/// the discipline reduces to: token present, OR destination outside the
/// repository working directory. A destination the working tree holds is then
/// written through a write operation, which takes the same token.
#[lore_macro::test_pub]
fn check_destination_access(
    repository_path: &Path,
    output: &str,
    token: Option<&RepositoryWriteToken>,
) -> Result<(), WriteError> {
    if token.is_some() {
        return Ok(());
    }
    if is_path_inside_repository(repository_path, output) {
        return Err(WriteRequired.into());
    }
    Ok(())
}

/// Where `output` names, and the path the working tree holds it at where it holds it at all.
///
/// A destination the tree holds is written through an operation on it, so a virtual filesystem
/// answers for it. One outside the root, or under the dot directory, is written to the host
/// filesystem as named.
fn write_destination(
    repository_path: &Path,
    output: &str,
) -> Result<(PathBuf, Option<RelativePath>), WriteError> {
    let destination = if Path::new(output).is_absolute() {
        PathBuf::from(output)
    } else {
        crate::util::path::make_absolute(output).map_err(|_err| InvalidPath {
            path: output.to_string(),
        })?
    };
    Ok((
        destination,
        repository_relative_path(repository_path, output),
    ))
}

/// Refuses a destination a write must not replace.
///
/// A directory is never one. A file already there is one only under `--force`, so a write never
/// silently replaces content the user named only the destination of.
fn require_free_destination(held: FileInfo, destination: &Path) -> Result<(), WriteError> {
    let occupied = match held {
        FileInfo::NotExist => false,
        FileInfo::Directory => true,
        FileInfo::File { .. } | FileInfo::Symlink { .. } => !execution_context().globals().force(),
    };
    if occupied {
        return Err(InvalidPath {
            path: destination.display().to_string(),
        }
        .into());
    }
    Ok(())
}

/// What the host filesystem holds at `destination`, for a destination no operation covers.
async fn host_file_info(destination: &Path) -> Result<FileInfo, WriteError> {
    match lore_io::IoDriver::global().stat(destination).await {
        Ok(stat) => Ok(FileInfo::from_stat(&stat)),
        Err(err) if err.kind() == tokio::io::ErrorKind::NotFound => Ok(FileInfo::NotExist),
        Err(err) => Err(WriteError::internal_with_context(
            err,
            "checking output destination",
        )),
    }
}

/// Writes `path` of `options.revision`, or of the staged tree, to `output`.
///
/// A cancel of the call stops it while it resolves the revision, before it writes, and between two
/// fragments of a file of several fragments.
pub(crate) async fn write_file(
    repository: Arc<RepositoryContext>,
    token: Option<&RepositoryWriteToken>,
    path: String,
    output: String,
    options: WriteFileOptions,
) -> Result<(), WriteError> {
    check_destination_access(repository.require_path()?, output.as_str(), token)?;

    let relative_path = RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        .forward::<WriteError>("resolving user path")?;

    let (signature, current_revision) = if let Some(revision) = options.revision {
        let resolved = revision::resolve(
            repository.clone(),
            revision.as_str(),
            execution_context().globals().search_location(),
        )
        .await
        .map_err(|err| {
            forward_refusal_or_cancel(err, "resolving the revision", |err| {
                WriteError::RevisionNotFound(
                    RevisionNotFound {
                        revision: revision.clone(),
                    }
                    .chain_err_from(err, "revision not found"),
                )
            })
        })?;
        (resolved, Hash::default())
    } else {
        let (current_revision, _current_branch) = crate::instance::load_current_anchor(&repository)
            .await
            .forward::<WriteError>("Failed to deserialize current revision anchor")?;
        let staged_revision = crate::instance::load_staged_revision(&repository)
            .await
            .ok()
            .flatten()
            .unwrap_or(current_revision);
        (staged_revision, current_revision)
    };

    let (destination, tracked) = write_destination(repository.require_path()?, output.as_str())?;

    let state = state::State::deserialize_staged(repository.clone(), signature, current_revision)
        .await
        .forward::<WriteError>("Failed to deserialize state")?;

    let Some((node_id, (link_repository, link_state))) = state
        .locate_held_node_below_if_present(repository.clone(), ROOT_NODE, relative_path.as_str())
        .await
        .forward_any::<WriteError>("finding the node")?
        .map(state::HeldNode::into_parts)
    else {
        return Err(FileNotFound {
            resource: relative_path.to_string(),
        }
        .into());
    };

    let node = link_state
        .node(link_repository.clone(), node_id)
        .await
        .map_err(|err| {
            forward_refusal_or(err, "reading the node", |_err| {
                WriteError::from(FileNotFound {
                    resource: relative_path.to_string(),
                })
            })
        })?;

    if !node.is_file() {
        return Err(FileNotFound {
            resource: relative_path.to_string(),
        }
        .into());
    }

    check_cancelled()?;
    if let Some(tracked) = &tracked {
        let token = token.ok_or(WriteRequired)?;
        with_write_operation(&repository, token, async |operation| {
            require_free_destination(
                operation
                    .file_info(tracked)
                    .await
                    .forward_any::<WriteError>("Failed to check the output destination")?,
                &destination,
            )?;
            set_file_to_node::<WriteError>(&operation, link_repository.clone(), &node, tracked)
                .await
                .map(|_written| ())
        })
        .await?;
    } else {
        require_free_destination(host_file_info(&destination).await?, &destination)?;
        // Checked only here: the tracked destination is written through a filesystem
        // operation, which writes nothing in a dry run.
        if !execution_context().globals().dry_run() {
            let written = immutable::read_into_file(
                link_repository.clone(),
                node.address,
                destination.as_path(),
                None,
                immutable::read_options_from_repository(&repository),
            )
            .await
            .forward::<WriteError>("Failed to write file")?
            .1;

            // Taken from the write where it answered one. The multi-fragment path answers none,
            // since the handle travels through the defragment pipeline, so that case is the one
            // that still asks.
            let stat = match written {
                Some(stat) => stat,
                None => lore_io::IoDriver::global()
                    .stat(destination.as_path())
                    .await
                    .internal("Failed to write file")?,
            };

            util::fs::metadata_set_executable(
                destination.as_path(),
                Some(&stat),
                node.mode & NodeFileMode::Executable == NodeFileMode::Executable,
            )
            .await;
        }
    }

    event::LoreEvent::FileWrite(LoreFileWriteEventData {
        path: destination.into(),
    })
    .send();

    Ok(())
}

/// Boxed version of [`write_file`] for cross-crate use.
pub fn write_file_boxed(
    repository: Arc<RepositoryContext>,
    token: Option<&RepositoryWriteToken>,
    path: String,
    output: String,
    options: WriteFileOptions,
) -> crate::BoxFuture<'_, Result<(), WriteError>> {
    Box::pin(write_file(repository, token, path, output, options))
}

/// Writes the content `address` names to `output`.
///
/// A cancel of the call stops it before it writes and between two fragments of a file of several
/// fragments: `output` is left as it was, but with direct write, which leaves it part written. A
/// file of one fragment is written whole once its write starts, and once written, nothing stops
/// the call before it reports the write.
pub async fn write_address(
    repository: Arc<RepositoryContext>,
    token: Option<&RepositoryWriteToken>,
    address: String,
    output: String,
    _options: WriteAddressOptions,
) -> Result<(), WriteError> {
    check_destination_access(repository.require_path()?, output.as_str(), token)?;

    let address_value = Address::from_str(&address).map_err(|_err| {
        WriteError::from(InvalidAddress {
            address: address.clone(),
        })
    })?;

    let (destination, tracked) = write_destination(repository.require_path()?, output.as_str())?;

    check_cancelled()?;
    if let Some(tracked) = &tracked {
        let token = token.ok_or(WriteRequired)?;
        with_write_operation::<_, WriteError, _>(&repository, token, async |operation| {
            require_free_destination(
                operation
                    .file_info(tracked)
                    .await
                    .forward_any::<WriteError>("Failed to check the output destination")?,
                &destination,
            )?;
            operation
                .set_file_to_immutable_store_contents(repository.clone(), address_value, tracked)
                .await
                .forward_any::<WriteError>("Failed to write file")?;
            Ok(())
        })
        .await?;
    } else {
        require_free_destination(host_file_info(&destination).await?, &destination)?;
        if !execution_context().globals().dry_run() {
            immutable::read_into_file(
                repository.clone(),
                address_value,
                destination.as_path(),
                None,
                immutable::read_options_from_repository(&repository),
            )
            .await
            .forward::<WriteError>("Failed to write file")?;
        }
    }

    event::LoreEvent::FileWrite(LoreFileWriteEventData {
        path: destination.into(),
    })
    .send();

    Ok(())
}

/// [`write_address`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn write_address_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    token: Option<&'a RepositoryWriteToken>,
    address: String,
    output: String,
    options: WriteAddressOptions,
) -> impl Future<Output = Result<(), WriteError>> + Send + 'a {
    write_address(repository, token, address, output, options)
}
