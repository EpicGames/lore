// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::num::NonZeroUsize;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::change;
use crate::change::NodeChange;
use crate::errors::Cancelled;
use crate::errors::InvalidArguments;
use crate::errors::SlowDown;
use crate::filter::FilterMode;
use crate::fs::filesystem_provider::FilesystemDiffIntent;
use crate::fs::filesystem_provider::FilesystemDiffTree;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::with_read_operation;
use crate::lore_debug;
use crate::path::emit_path_ignore;
use crate::repository::RepositoryContext;
use crate::state;
use crate::state::DiffFlags;
use crate::state::State;
use crate::util::path::RelativePath;

#[error_set]
pub enum DiffError {
    Cancelled,
    InvalidArguments,
    SlowDown,
}

/// How many changes one path's walk may run ahead of the task forwarding them on.
///
/// Shallower than a walk read directly would take, on two counts: there is one of these per
/// requested path, and every change one holds is held a second time in the shared channel it is
/// forwarded to. What depth is for is keeping a walk's parallelism busy, and a walk that is
/// already running behind a second channel has that.
const PATH_LOOKAHEAD: NonZeroUsize = NonZeroUsize::new(256).expect("a nonzero literal");

/// Calculate the difference between two revisions, as the set of changes
/// that describe going from revision 'source' to revision 'target',
/// optionally filtered by a set of paths. Emits each change into `tx` as
/// the per-path tasks discover them; concurrent per-path tasks may
/// interleave their items on the channel. A link whose node changes is
/// reported once as a change of its node, under
/// [`state::DiffFlags::NotesLinkNodes`].
///
/// Each per-path task streams its `state::diff` output directly into the
/// shared sender, buffering no more than `PATH_LOOKAHEAD`, so a slow
/// consumer holds its walk back rather than being outrun by it. Items arrive in
/// `state::diff`'s natural walk order (sorted by name-hash within each
/// subtree pair) and per-path blocks may interleave by completion order.
/// Callers that need a globally-sorted `Vec` drain via `collect_stream`
/// and apply `change::sort_by_path` themselves, or sort client-side after
/// consuming the stream.
pub async fn diff_revision_paths(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Arc<State>,
    paths: Option<Vec<RelativePath>>,
    tx: mpsc::Sender<Result<NodeChange, DiffError>>,
) -> Result<(), DiffError> {
    let mut tasks: JoinSet<Result<(), DiffError>> = JoinSet::new();
    let paths = paths.unwrap_or_else(|| vec![RelativePath::new()]);
    for path in paths.iter() {
        let repository = repository.clone();
        let state_source = state_source.clone();
        let state_target = state_target.clone();
        let path = if !path.is_empty() {
            Some(path.clone())
        } else {
            None
        };
        let task_tx = tx.clone();

        lore_spawn!(tasks, async move {
            let walker_repo = repository.clone();
            let mut walk =
                state::ChangeStream::spawn_with_lookahead(PATH_LOOKAHEAD, async move |changes| {
                    state::diff_flagged(
                        walker_repo.clone(),
                        state_source,
                        walker_repo,
                        state_target,
                        path,
                        None,
                        DiffFlags::NotesLinkNodes,
                        &changes,
                        FilterMode::View,
                    )
                    .await
                });
            loop {
                let Some(change) = walk.next().await else {
                    break;
                };
                let permit = match task_tx
                    .reserve()
                    .await
                    .internal("revision diff receiver dropped")
                {
                    Ok(permit) => permit,
                    Err(err) => {
                        // Abandoned rather than dropped, so the walk is joined on every path:
                        // closing its channel stops it at its next emit, and this task reports
                        // once it has. The walk's complaint that its receiver went away is this
                        // task's own doing, so the failure that caused it is the one reported.
                        walk.abandon().await;
                        return Err(DiffError::from(err));
                    }
                };
                permit.send(Ok(change));
            }
            walk.finish()
                .await
                .forward_any::<DiffError>("calculating revision diff")?;
            Ok(())
        });
    }

    // Drop the parent sender clone so the receiver completes once all task
    // clones drop their senders.
    drop(tx);

    let mut final_error: Result<(), DiffError> = Ok(());
    let mut task_error: Result<(), DiffError> = Ok(());
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                final_error = Err(err);
            }
            Err(join_err) => {
                task_error = Err(DiffError::internal_with_context(
                    join_err,
                    "revision diff task failed",
                ));
            }
        }
    }
    final_error?;
    task_error?;

    Ok(())
}

/// [`diff_revision_paths`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub fn diff_revision_paths_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Arc<State>,
    paths: Option<Vec<RelativePath>>,
    tx: mpsc::Sender<Result<NodeChange, DiffError>>,
) -> impl Future<Output = Result<(), DiffError>> + Send + 'static {
    diff_revision_paths(repository, state_source, state_target, paths, tx)
}

pub async fn diff_filesystem_paths(
    repository: Arc<RepositoryContext>,
    state_from: Arc<State>,
    state_current: Arc<State>,
    paths: Option<Vec<RelativePath>>,
) -> Result<Vec<NodeChange>, DiffError> {
    let filesystem = repository.file_system();
    with_read_operation(filesystem, async |operation| {
        diff_filesystem_paths_in(operation, repository, state_from, state_current, paths).await
    })
    .await
}

/// The changes every path in `paths` shows against the filesystem, walked concurrently
/// through one operation.
async fn diff_filesystem_paths_in(
    operation: Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    state_from: Arc<State>,
    state_current: Arc<State>,
    paths: Option<Vec<RelativePath>>,
) -> Result<Vec<NodeChange>, DiffError> {
    let mut tasks: JoinSet<Result<Vec<NodeChange>, DiffError>> = JoinSet::new();
    let paths = paths.unwrap_or_else(|| vec![RelativePath::new()]);
    for path in paths.iter() {
        let repository = repository.clone();
        let state_from = state_from.clone();
        let state_current = state_current.clone();
        let path = path.clone();
        let operation = operation.clone();
        let exists = if !path.is_empty() {
            let mut exists_in_state = false;
            let mut exists_in_filesystem = false;

            let found = state_from
                .locate_node(repository.clone(), path.as_str())
                .await
                .unwrap_or_default();
            if found.is_valid() {
                exists_in_state = true;
            } else {
                let repository_path = path.clone();
                exists_in_filesystem = operation
                    .file_info(&repository_path)
                    .await
                    .forward_any::<DiffError>("Failed to describe a path to diff")?
                    .exists();
            }

            if !exists_in_state && !exists_in_filesystem {
                emit_path_ignore(path.as_str()).await;
                lore_debug!("Ignoring invalid path: {path}");
            }

            exists_in_state || exists_in_filesystem
        } else {
            true
        };

        if exists {
            lore_spawn!(tasks, {
                async move {
                    if !path.is_empty() {
                        lore_debug!(
                            "Calculating deltas against filesystem path: {}",
                            path.as_str()
                        );
                    } else {
                        lore_debug!("Calculating deltas against filesystem for full repository");
                    }

                    let mut changes = state::diff_filesystem(
                        &operation,
                        FilesystemDiffTree {
                            repository: repository.clone(),
                            state: state_from,
                        },
                        FilesystemDiffTree {
                            repository: repository.clone(),
                            state: state_current,
                        },
                        if !path.is_empty() { Some(path) } else { None },
                        FilterMode::Full,
                        FilesystemDiffIntent::Report,
                        std::sync::Arc::new(Vec::new()),
                    )
                    .await
                    .forward_any::<DiffError>("calculating filesystem diff")?
                    .collect()
                    .await
                    .forward_any::<DiffError>("calculating filesystem diff")?;

                    lore_debug!("Found {} file system changes", changes.len());

                    change::sort_by_path(&mut changes);

                    Ok(changes)
                }
            });
        }
    }

    let mut changes = vec![];
    let mut final_error: Result<(), DiffError> = Ok(());
    let mut task_error: Result<(), DiffError> = Ok(());
    while let Some(result) = tasks.join_next().await {
        if let Ok(result) = result {
            match result {
                Ok(mut result) => {
                    changes.append(&mut result);
                }
                Err(err) => {
                    final_error = Err(err);
                }
            }
        } else {
            task_error = Err(DiffError::internal_with_context(
                result.unwrap_err(),
                "filesystem diff task failed",
            ));
        }
    }
    final_error?;
    task_error?;

    change::sort_by_path(&mut changes);

    Ok(changes)
}

/// The most symbolic link paths a [`SymlinkValidationError::Invalid`] names before it counts
/// the rest.
pub const MAX_NAMED_INVALID_SYMLINKS: usize = 20;

/// Why a revision's symbolic links failed validation.
#[derive(Debug)]
pub enum SymlinkValidationError {
    /// The diff or a target text read failed.
    Internal(String),
    /// One or more symbolic link nodes are invalid at their paths: the target text breaks a
    /// lexical rule at the node's depth, is over the length limit or not the node's stated size,
    /// or the node sits at the root ignore file's path.
    Invalid {
        /// Up to [`MAX_NAMED_INVALID_SYMLINKS`] refused paths.
        named: Vec<String>,
        /// Every refused path, named ones included.
        count: usize,
    },
}

impl std::fmt::Display for SymlinkValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal(reason) => write!(f, "validating symbolic links: {reason}"),
            Self::Invalid { named, count } => {
                write!(
                    f,
                    "invalid symbolic link target text at {} path{}: {}",
                    count,
                    if *count == 1 { "" } else { "s" },
                    named.join(", ")
                )?;
                if *count > named.len() {
                    write!(f, " and {} more", count - named.len())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for SymlinkValidationError {}

/// Validates every symbolic link node that `state_target` adds or modifies relative to
/// `state_source`, as a server does on push: each such node's text is read, at most
/// [`crate::util::symlink::MAX_SYMLINK_TEXT_BYTES`] + 1 bytes, and checked lexically at the
/// node's path, against the repository's own root. Every node below a moved or renamed
/// directory comes through the diff as added, so it is checked at its new depth. A valid text
/// that names no node is broken, not invalid, and passes.
pub async fn validate_symbolic_links_between(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Arc<State>,
) -> Result<(), SymlinkValidationError> {
    let (tx, mut rx) = mpsc::channel(256);
    let walk = lore_spawn!(diff_revision_paths(
        repository.clone(),
        state_source,
        state_target,
        None,
        tx
    ));
    let mut named: Vec<String> = Vec::new();
    let mut count = 0usize;
    while let Some(change) = rx.recv().await {
        let change = change.map_err(|err| SymlinkValidationError::Internal(err.to_string()))?;
        if change.action == change::FileAction::Delete {
            continue;
        }
        let to = &change.to;
        if to.mode & crate::node::NodeFileMode::SYMBOLIC_LINK == 0 {
            continue;
        }
        let path = change.path().clone();
        if !node_link_text_valid(&repository, to, &path).await {
            count += 1;
            if named.len() < MAX_NAMED_INVALID_SYMLINKS {
                named.push(path.as_str().to_owned());
            }
        }
    }
    walk.await
        .map_err(|err| SymlinkValidationError::Internal(err.to_string()))?
        .map_err(|err| SymlinkValidationError::Internal(err.to_string()))?;
    if count > 0 {
        Err(SymlinkValidationError::Invalid { named, count })
    } else {
        Ok(())
    }
}

/// Whether the symbolic link node `to` holds valid text at `path`: its content reads as at most
/// 1023 bytes of UTF-8 exactly its stated size, the text passes the lexical rules at the
/// node's depth, and the path is not the root ignore file's.
async fn node_link_text_valid(
    repository: &Arc<RepositoryContext>,
    to: &change::NodeChangeState,
    path: &RelativePath,
) -> bool {
    use crate::util::symlink::MAX_SYMLINK_TEXT_BYTES;
    use crate::util::symlink::is_root_ignore_file_path;
    use crate::util::symlink::link_depth;
    use crate::util::symlink::validate_link_text;

    if is_root_ignore_file_path(path) {
        return false;
    }
    let size = to
        .mapping
        .state
        .node(repository.clone(), to.mapping.node)
        .await
        .map_or(0, |node| node.size);
    if size as usize > MAX_SYMLINK_TEXT_BYTES {
        return false;
    }
    let text = match crate::immutable::read(
        repository.clone(),
        to.address,
        Some(0..MAX_SYMLINK_TEXT_BYTES + 1),
        crate::immutable::read_options_from_repository(repository),
    )
    .await
    {
        Ok(text) => text,
        Err(_) => return false,
    };
    if text.len() as u64 != size {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&text) else {
        return false;
    };
    validate_link_text(text, link_depth(path)).is_ok()
}
