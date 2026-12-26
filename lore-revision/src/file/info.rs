// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;

use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use zerocopy::FromZeros;

use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::errors::*;
use crate::event;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::fs::filesystem_provider::FileInfo;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::with_read_operation;
use crate::immutable;
use crate::interface::LoreString;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::metadata::find::file_node;
use crate::node::Node;
use crate::node::NodeFileMode;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::ROOT_NODE;
use crate::node::SiblingCycleGuard;
use crate::repository::RepositoryContext;
use crate::repository::is_reserved_node_name;
use crate::revision;
use crate::state::FoundNode;
use crate::state::NodeComparison;
use crate::state::State;
use crate::state::StateNodeChildrenIterator;
use crate::util::path::RelativePath;
use crate::util::serde::u8_as_bool;

#[error_set]
pub enum InfoError {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    InvalidPath,
    RevisionNotFound,
    FileNotFound,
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
    WriteRequired,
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

/// Data for the event reporting information about a single file or directory.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileInfoEventData {
    /// Path of the file or directory, spelled as its tree holds it, or as requested inside a link.
    pub path: LoreString,
    /// Context identifying the file or directory.
    pub context: Context,
    /// Content hash of the file or directory.
    pub hash: Hash,
    /// Set when the entry is a file.
    #[serde(with = "u8_as_bool")]
    pub is_file: u8,
    /// Set when the entry is a directory.
    #[serde(with = "u8_as_bool")]
    pub is_dir: u8,
    /// Set when the entry has been modified.
    #[serde(with = "u8_as_bool")]
    pub flag_modified: u8,
    /// Set when the entry has been deleted.
    #[serde(with = "u8_as_bool")]
    pub flag_deleted: u8,
    /// Set when the entry has been added.
    #[serde(with = "u8_as_bool")]
    pub flag_added: u8,
    /// Set when the entry is in conflict.
    #[serde(with = "u8_as_bool")]
    pub flag_conflict: u8,
    /// File mode bits 0 to 12, the caller's, of which Lore reads bit 0 as the executable bit.
    /// Bits 13 to 15, which Lore reserves, read as zero.
    pub mode: u16,
    /// Size of the entry in the repository, in bytes.
    pub size: u64,
    /// Size of the entry on the local filesystem, in bytes.
    pub local_size: u64,
    /// Address the entry's local content hashes to, zero where nothing was compared.
    pub local_hash: Hash,
    /// Size of the entry after filters are applied, in bytes.
    pub filter_size: u64,
    /// Mount of the innermost link the entry is in or is, empty outside a link.
    #[serde(skip_serializing_if = "LoreString::is_empty")]
    pub link_path: LoreString,
    /// Repository that link mounts, zero outside a link.
    #[serde(skip_serializing_if = "RepositoryId::is_zero")]
    pub link_repository: RepositoryId,
    /// Revision that link pins in the tree the entry is read from, the staged tree for an added
    /// entry; zero outside a link.
    #[serde(skip_serializing_if = "Hash::is_zero")]
    pub link_revision: Hash,
}

#[derive(Clone, Debug)]
pub struct InfoOptions {
    /// Optional revision specifier
    pub revision: Option<String>,
    /// Calculate the filtered local filesystem hash and size
    pub local: bool,
    /// Calculate the filtered repository size
    pub filtered: bool,
}

pub async fn info(
    repository: Arc<RepositoryContext>,
    paths: Vec<RelativePath>,
    options: InfoOptions,
) -> Result<(), InfoError> {
    let (state, tree) = info_trees(&repository, options.revision).await?;

    with_read_operation(repository.file_system(), async |operation| {
        let mut tasks = JoinSet::new();
        for path in paths.iter() {
            lore_debug!("Info path: {path}");

            let operation = operation.clone();
            let repository = repository.clone();
            let state = state.clone();
            let tree = tree.clone();
            let path = path.clone();

            lore_spawn!(tasks, async move {
                info_path(
                    operation,
                    repository,
                    state,
                    tree,
                    path,
                    RequestedSizes {
                        local: options.local,
                        filtered: options.filtered,
                    },
                )
                .await
            });
        }

        let mut failure: Option<InfoError> = None;
        while let Some(result) = tasks.join_next().await {
            let inner = result
                .internal("Internal task failure")
                .map_err(InfoError::from)
                .flatten();
            failure = failure.or(inner.err());
        }

        if let Some(err) = failure {
            return Err(err);
        }

        Ok(())
    })
    .await
}

/// [`info`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn info_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    paths: Vec<RelativePath>,
    options: InfoOptions,
) -> impl Future<Output = Result<(), InfoError>> + Send + 'static {
    info(repository, paths, options)
}

/// The revision `file info` reports from, and the tree that decides what is tracked and is measured:
/// `revision` where it names one, both of them; otherwise the current revision, and the staged
/// tree where something is staged, as [`State::tracks`] decides for status, staging and locks.
/// Where they are one tree, both hold the same `Arc`, which [`info_path`] compares.
async fn info_trees(
    repository: &Arc<RepositoryContext>,
    revision: Option<String>,
) -> Result<(Arc<State>, InfoTree), InfoError> {
    if let Some(revision_spec) = revision {
        let signature = revision::resolve(
            repository.clone(),
            revision_spec.as_str(),
            execution_context().globals().search_location(),
        )
        .await
        .map_err(|err| {
            forward_refusal_or(err, "resolving the revision", |_err| {
                InfoError::from(RevisionNotFound {
                    revision: revision_spec,
                })
            })
        })?;
        let state = State::deserialize(repository.clone(), signature)
            .await
            .forward::<InfoError>("Failed deserializing revision state")?;
        return Ok((state.clone(), InfoTree::committed(state)));
    }
    let (current_revision, _current_branch) = crate::instance::load_current_anchor(repository)
        .await
        .forward::<InfoError>("Failed deserializing revision state")?;
    let state = State::deserialize(repository.clone(), current_revision)
        .await
        .forward::<InfoError>("Failed deserializing revision state")?;
    let Some(staged) = crate::instance::load_staged_revision(repository)
        .await
        .ok()
        .flatten()
    else {
        return Ok((state.clone(), InfoTree::committed(state)));
    };
    let tree = State::deserialize_staged(repository.clone(), staged, current_revision)
        .await
        .forward::<InfoError>("Failed deserializing the staged state")?;
    tree.hold_current_where_staged_on(&state);
    Ok((
        state,
        InfoTree {
            state: tree,
            mode: FilterMode::TRACKED,
        },
    ))
}

/// The tree `file info` measures sizes against, and the mode a walk over its nodes asks the filter
/// in: the view alone for a revision, which tracks every node it holds, and the view and the ignore
/// rules for what it does not track for the staged tree.
#[derive(Clone)]
struct InfoTree {
    state: Arc<State>,
    mode: FilterMode,
}

impl InfoTree {
    fn committed(state: Arc<State>) -> Self {
        Self {
            state,
            mode: FilterMode::View,
        }
    }

    /// The tree of `state`, a link's revision below this tree. A committed revision tracks every
    /// node it holds, so the view alone decides there; a staged one keeps this tree's mode.
    fn linked(&self, state: Arc<State>) -> Self {
        let mode = if state.revision_number() == 0 {
            self.mode
        } else {
            FilterMode::View
        };
        Self { state, mode }
    }

    /// The node this tree holds at `path`, with the repository and tree holding it, and the mount
    /// of the innermost link the path crosses: a link's tree where it crosses one, and
    /// `repository` and this tree otherwise.
    async fn locate<'p>(
        &self,
        repository: &Arc<RepositoryContext>,
        path: &'p RelativePath,
    ) -> Result<Option<(MeasuredNode, Option<&'p str>)>, InfoError> {
        let Some(found) = absent_unless_refused::<_, _, InfoError>(
            self.state
                .locate_node(repository.clone(), path.as_str())
                .await,
            "finding the node",
        )?
        .filter(FoundNode::is_valid_or_root) else {
            return Ok(None);
        };
        let mount = found.mount(path.as_str());
        let held = found.held((repository.clone(), self.state.clone()));
        let node = held.read().await.map_err(|err| {
            forward_refusal_or(err, "reading the node", |_err| {
                InfoError::from(FileNotFound {
                    resource: path.to_string(),
                })
            })
        })?;
        let (node_id, (repository, state)) = held.into_parts();
        let tree = if mount.is_some() {
            self.linked(state)
        } else {
            self.clone()
        };
        Ok(Some((
            MeasuredNode {
                repository,
                tree,
                node,
                node_id,
            },
            mount,
        )))
    }
}

/// Reports `path` as `state_current` holds it, with the sizes `sizes` asks for measured against
/// `tree`. A path `state_current` does not hold is reported added, and is measured as `tree` holds
/// it, or, where `tree` holds nothing there, left out of the local size where the filter leaves
/// it out.
async fn info_path(
    operation: Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    tree: InfoTree,
    path: RelativePath,
    sizes: RequestedSizes,
) -> Result<(), InfoError> {
    let RequestedSizes { local, filtered } = sizes;
    // Compared rather than taken as an `Option` of the staged tree, which grows this future.
    let measured_is_current = Arc::ptr_eq(&tree.state, &state_current);
    let found = if measured_is_current {
        tree.locate(&repository, &path).await?
    } else {
        InfoTree::committed(state_current)
            .locate(&repository, &path)
            .await?
    };
    // Read through a reference: moved out, its parts would sit beside its storage in the future.
    if let Some((found, mount)) = &found {
        let mount = *mount;
        let reported_path = if mount.is_some() {
            path.to_string()
        } else {
            found
                .tree
                .state
                .node_path(found.repository.clone(), found.node_id)
                .await
                .map_err(|err| {
                    forward_refusal_or(err, "reading the node path", |_err| {
                        InfoError::from(FileNotFound {
                            resource: path.to_string(),
                        })
                    })
                })?
        };
        let node = &found.node;
        let address_context = if node.is_file() {
            node.address.context
        } else {
            Context::new_zeroed()
        };

        lore_debug!("Info local {local} and filtered {filtered}");
        let measured = if !(local || filtered) {
            None
        } else if measured_is_current {
            Some(MeasuredNode {
                repository: found.repository.clone(),
                tree: found.tree.clone(),
                node: *node,
                node_id: found.node_id,
            })
        } else {
            tree.locate(&repository, &path)
                .await?
                .map(|(measured, _)| measured)
        };
        let mut local_filtered = match measured {
            Some(measured) => {
                calculate_local_filtered_size_hash(operation.clone(), path.clone(), measured, sizes)
                    .await?
            }
            None => LocalFiltered::default(),
        };

        let mut is_deleted = false;
        if local_filtered.local_size == 0 {
            let described = operation
                .file_info(&path)
                .await
                .forward_any::<InfoError>("Failed to describe a file")?;
            match described {
                info if info.is_file() => {
                    let (comparison, local_hash) =
                        compare_to_node(&operation, &found.repository, node, info.size(), &path)
                            .await?;
                    local_filtered.local_size = info.size();
                    local_filtered.local_hash = local_hash;
                    local_filtered.comparison = Some(comparison);
                }
                info if info.exists() => {}
                _ => is_deleted = true,
            }
        }

        let is_modified = matches!(local_filtered.comparison, Some(NodeComparison::Differs));

        let node_size = if found.node_id == ROOT_NODE {
            let tree = found
                .tree
                .state
                .tree(found.repository.clone())
                .await
                .forward::<InfoError>("Failed deserializing revision state")?;
            tree.size
        } else {
            node.size
        };
        let linked = LinkedFrom::of(
            &found.repository,
            &found.tree.state,
            node,
            mount,
            &reported_path,
        );
        event::LoreEvent::FileInfo(LoreFileInfoEventData {
            path: reported_path.into(),
            context: address_context,
            hash: node.address.hash,
            is_file: node.is_file().into(),
            is_dir: (node.is_directory() || node.is_link()).into(),
            flag_modified: is_modified.into(),
            flag_deleted: is_deleted.into(),
            flag_added: 0,
            flag_conflict: 0,
            size: node_size,
            mode: NodeFileMode::caller_bits(node.mode),
            local_size: local_filtered.local_size,
            local_hash: local_filtered.local_hash,
            filter_size: local_filtered.filtered_size,
            link_path: linked.path,
            link_repository: linked.repository,
            link_revision: linked.revision,
        })
        .send();

        if let Some(metadata) =
            file_node(found.repository.clone(), &found.tree.state, found.node_id)
                .await
                .forward::<InfoError>("reading the file metadata")?
        {
            event::metadata::send(&metadata);
        }
    } else {
        let info = operation
            .file_info(&path)
            .await
            .forward_any::<InfoError>("Failed to describe a path")?;
        if info.exists() {
            let held = if measured_is_current {
                None
            } else {
                tree.locate(&repository, &path).await?
            };
            let linked = held
                .as_ref()
                .map_or_else(LinkedFrom::default, |(held, mount)| {
                    LinkedFrom::of(
                        &held.repository,
                        &held.tree.state,
                        &held.node,
                        *mount,
                        path.as_str(),
                    )
                });
            // Boxed: a path the current revision does not hold but the staged tree does is rare,
            // and inline the measure would sit beside `linked` in every path's future.
            let local_filtered = match held {
                Some((held, _)) if local || filtered => {
                    Box::pin(calculate_local_filtered_size_hash(
                        operation.clone(),
                        path.clone(),
                        held,
                        sizes,
                    ))
                    .await?
                }
                _ => LocalFiltered {
                    local_size: untracked_local_size(&repository, &path, info),
                    ..LocalFiltered::default()
                },
            };
            event::LoreEvent::FileInfo(LoreFileInfoEventData {
                path: path.into(),
                context: Context::default(),
                hash: Hash::default(),
                is_file: info.is_file().into(),
                is_dir: info.is_dir().into(),
                flag_modified: 0,
                flag_deleted: 0,
                flag_added: 1,
                flag_conflict: 0,
                size: 0,
                mode: 0,
                local_size: local_filtered.local_size,
                local_hash: local_filtered.local_hash,
                filter_size: local_filtered.filtered_size,
                link_path: linked.path,
                link_repository: linked.repository,
                link_revision: linked.revision,
            })
            .send();
        }
    }

    Ok(())
}

/// The innermost link a file info entry is in or is, zero outside a link the caller may read.
#[lore_macro::test_pub]
#[derive(Default)]
struct LinkedFrom {
    path: LoreString,
    repository: RepositoryId,
    revision: Hash,
}

impl LinkedFrom {
    /// `node` itself where it is a link the caller may read, reported at `path`. Otherwise the link
    /// `state` of `repository` was reached through, mounted at `mount`, and none outside a link.
    #[lore_macro::test_pub]
    fn of(
        repository: &RepositoryContext,
        state: &State,
        node: &Node,
        mount: Option<&str>,
        path: &str,
    ) -> Self {
        if node.is_link() {
            let link = node.linked_node();
            if repository.can_read_link(link.repository) {
                return Self {
                    path: path.into(),
                    repository: link.repository,
                    revision: link.revision,
                };
            }
        }
        let Some(mount) = mount else {
            return Self::default();
        };
        Self {
            path: mount.into(),
            repository: repository.id,
            revision: state.revision(),
        }
    }
}

/// What the working tree's entry at `path`, described by `info`, adds to the local size where the
/// measured tree holds nothing there: nothing where the filter leaves it out, emitting a
/// `LoreEvent::FilterExclude` there.
fn untracked_local_size(
    repository: &RepositoryContext,
    path: &RelativePath,
    info: FileInfo,
) -> u64 {
    if repository
        .filter
        .emit_excludes(path, info.is_dir(), FilterMode::Full)
    {
        0
    } else {
        info.size()
    }
}

/// Which sizes a request asked to be walked for, neither of which is cheap on a directory.
#[derive(Clone, Copy)]
struct RequestedSizes {
    /// Walk the working tree below the path.
    local: bool,
    /// Walk the state below the path, counting what the filter admits.
    filtered: bool,
}

/// How the working tree's file at `relative_path` compares to `node`.
///
/// Measured through `operation` against the fragmentation the content was stored under, which is
/// what a hash of the file taken on its own cannot answer for. `file_size` is the size already
/// measured, which settles a differing one without reading anything.
async fn compare_to_node(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: &Arc<RepositoryContext>,
    node: &Node,
    file_size: u64,
    relative_path: &RelativePath,
) -> Result<(NodeComparison, Hash), InfoError> {
    let comparison = crate::state::file_matches_node(
        repository.clone(),
        node,
        file_size,
        0,
        relative_path,
        operation,
        &lore_storage::ContentHashes::default(),
    )
    .await
    .forward_with::<InfoError, _>(|| format!("Failed to compare local file: {relative_path}"))?;

    let local_hash = match comparison {
        NodeComparison::Matches => node.address.hash,
        NodeComparison::Differs => {
            let source = operation
                .content_source(relative_path)
                .await
                .forward_with::<InfoError, _>(|| {
                    format!("naming the content of local file {relative_path}")
                })?;
            immutable::hash_file(repository.clone(), &source)
                .await
                .forward_with::<InfoError, _>(|| {
                    format!("Failed to hash local file: {relative_path}")
                })?
        }
        NodeComparison::Unreadable => Hash::default(),
    };

    Ok((comparison, local_hash))
}

/// What a path holds locally, and how that compared to the node where it was compared at all.
///
/// `comparison` is `None` where nothing was compared: a directory, a path the filter excludes, or
/// one the working tree holds no file at, and `local_hash` is zero for the same.
#[derive(Default)]
struct LocalFiltered {
    local_size: u64,
    local_hash: Hash,
    comparison: Option<NodeComparison>,
    filtered_size: u64,
}

/// The local and filtered sizes of `measured`, held at `relative_path`, and how the working tree's
/// file there compares to it. A link mount is measured as the directory it mounts ([`mount_of`]).
///
/// The ignore file has no say over what `measured`'s tree tracks ([`State::tracks`]): the path, the
/// walk over that tree and the walk over the working tree ask it only about what it does not track
/// ([ADR-00027](../../../docs/developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md)).
async fn calculate_local_filtered_size_hash(
    operation: Arc<InstanceReadOperationImpl>,
    relative_path: RelativePath,
    measured: MeasuredNode,
    sizes: RequestedSizes,
) -> Result<LocalFiltered, InfoError> {
    // Destructured into the bindings a mount reassigns, so the future holds each part once.
    let MeasuredNode {
        mut repository,
        mut tree,
        mut node,
        mut node_id,
    } = measured;
    let parent_states = repository.filter.parent_exclusion_states(&relative_path);
    let (_, reason) = repository
        .filter
        .child_tracked_reason(
            parent_states,
            &relative_path,
            node.is_directory_or_link(),
            FilterMode::TRACKED,
            || {
                tree.state.tracks(
                    &repository,
                    node_id,
                    NodeFlags::from_bits_retain(node.flags),
                )
            },
        )
        .await
        .forward_any::<InfoError>("reading the revision the measured tree was built on")?;
    if Filter::emit(&relative_path, reason) {
        return Ok(LocalFiltered::default());
    }

    if node.is_link() {
        let Some(mounted) = mount_of(&repository, &tree, &node).await? else {
            return Ok(LocalFiltered::default());
        };
        MeasuredNode {
            repository,
            tree,
            node,
            node_id,
        } = mounted;
    }

    if node.is_file() {
        let info = operation
            .file_info(&relative_path)
            .await
            .forward_any::<InfoError>("Failed to describe a file")?;
        if !info.is_file() {
            return Ok(LocalFiltered {
                filtered_size: node.size,
                ..LocalFiltered::default()
            });
        }

        let (comparison, local_hash) = if info.size() > 0 {
            let compared =
                compare_to_node(&operation, &repository, &node, info.size(), &relative_path)
                    .await?;
            (Some(compared.0), compared.1)
        } else {
            (None, Hash::default())
        };
        Ok(LocalFiltered {
            local_size: info.size(),
            local_hash,
            comparison,
            filtered_size: node.size,
        })
    } else if node.is_directory() {
        if sizes.filtered {
            let _ = tree.state.cache_fragments(repository.clone(), false).await;
        }
        // Get the local file sizes
        let local_size_repository = repository.clone();
        let local_size_relative_path = relative_path.clone();
        let local_size_operation = operation.clone();
        let local_size_held = HeldAncestor {
            repository: repository.clone(),
            state: tree.state.clone(),
            node: node_id,
            path_len: relative_path.as_str().len(),
        };
        let local_size_task = lore_spawn!(async move {
            if sizes.local {
                lore_debug!("Calculating local size");
                let local_info = local_size_operation
                    .file_info(&local_size_relative_path)
                    .await
                    .forward_any::<InfoError>("Failed to describe a path")?;
                calculate_local_size(
                    local_size_operation,
                    local_size_repository,
                    local_size_relative_path,
                    local_info,
                    parent_states,
                    Some(local_size_held),
                )
                .await
            } else {
                Ok(0)
            }
        });

        // Filter local directory and calculate sizes
        let filtered_size_repository = repository.clone();
        let filtered_size_relative_path = relative_path.clone();
        let filtered_size_task = lore_spawn!(async move {
            if sizes.filtered {
                lore_debug!("Calculating filtered size");
                calculate_filtered_size_recurse(
                    filtered_size_repository,
                    filtered_size_relative_path,
                    tree,
                    node,
                    node_id,
                    parent_states,
                )
                .await
            } else {
                Ok(0)
            }
        });

        let local_result = local_size_task.await;
        let filtered_result = filtered_size_task.await;

        let local_size = local_result
            .internal("Internal task failure")
            .map_err(InfoError::from)
            .flatten()?;
        let filtered_size = filtered_result
            .internal("Internal task failure")
            .map_err(InfoError::from)
            .flatten()?;

        Ok(LocalFiltered {
            local_size,
            filtered_size,
            ..LocalFiltered::default()
        })
    } else {
        Ok(LocalFiltered::default())
    }
}

/// Whether `path` names the repository's own directory, which no walk measures or descends into.
fn is_dot_directory(path: &RelativePath) -> bool {
    is_reserved_node_name(path.as_str())
}

/// What the file at `path`, holding `size` bytes, adds to the local size, which is nothing where
/// the repository's own directory stands there or the filter, asked in `mode` as
/// [`Filter::child_tracked_reason`] asks with `tracked`, which is awaited inline, leaves the path
/// out.
///
/// Measured where it is listed rather than in a walk of its own: the listing carries what the file
/// holds, so nothing here reads the working tree and a file costs no task and no boxed walk.
async fn local_file_size<F>(
    repository: &RepositoryContext,
    path: &RelativePath,
    size: u64,
    parent_states: FilterStates,
    mode: FilterMode,
    tracked: impl FnOnce() -> F,
) -> Result<u64, InfoError>
where
    F: Future<Output = Result<bool, InfoError>>,
{
    if is_dot_directory(path) {
        return Ok(0);
    }
    let (states, mut reason, asks) =
        repository
            .filter
            .child_untracked_reason(parent_states, path, false, mode);
    if asks && tracked().await? {
        reason = repository.filter.tracked_reason(states, path, false, mode);
    }
    Ok(if Filter::emit(path, reason) { 0 } else { size })
}

/// The nearest directory at or above where the local walk stands that the walk has found in the
/// measured tree, and tracks: the repository and state holding it, which are a link's below a
/// link mount, its node, and the length of its path.
#[lore_macro::test_pub]
#[derive(Clone)]
struct HeldAncestor {
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    node: NodeID,
    path_len: usize,
}

impl HeldAncestor {
    /// Whether this is the directory at `path` itself rather than one above it.
    fn is_at(&self, path: &RelativePath) -> bool {
        self.path_len == path.as_str().len()
    }
}

/// The measured tree's directory a child of the walked one is found in: the repository and state
/// holding it, its node, and its children by name hash, each with its node and flags.
struct HeldDirectory {
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    node: NodeID,
    children: Vec<(u64, NodeID, NodeFlags)>,
}

/// What the measured tree holds in a directory the local walk lists, read the first time an entry
/// the ignore rules would leave out asks about it.
enum HeldChildren {
    /// Not read yet: the nearest directory at or above it the walk has found, `None` where the tree
    /// tracks nothing there.
    Unread(Option<HeldAncestor>),
    /// The tree's directory there, `None` where it holds no directory there.
    Read(Option<HeldDirectory>),
}

impl HeldChildren {
    /// Whether the measured tree is known to track nothing at the directory, or below it.
    fn holds_nothing(&self) -> bool {
        matches!(self, Self::Unread(None) | Self::Read(None))
    }

    /// The node the measured tree holds at the child named `name_hash` of `path`, the directory
    /// the walk lists, and its flags, of the kind `is_directory` asks for: a directory or a link
    /// where it is set, and a file otherwise. Of two children sharing a folded name, the one of that
    /// kind answers.
    ///
    /// The directory's read is boxed: a cold path, taken once and only where the ignore rules
    /// would leave an entry out, which inline would sit in every directory's walk future.
    async fn find(
        &mut self,
        path: &RelativePath,
        name_hash: u64,
        is_directory: bool,
    ) -> Result<Option<(NodeID, NodeFlags)>, InfoError> {
        if let Self::Unread(ancestor) = self {
            let ancestor = ancestor.take();
            *self = Self::Read(Box::pin(read_held_directory(path, ancestor)).await?);
        }
        let Self::Read(Some(directory)) = self else {
            return Ok(None);
        };
        let children = &directory.children;
        let start = children.partition_point(|child| child.0 < name_hash);
        Ok(children[start..]
            .iter()
            .take_while(|child| child.0 == name_hash)
            .find(|child| child.2.contains(NodeFlags::File) != is_directory)
            .map(|child| (child.1, child.2)))
    }

    /// Whether the measured tree tracks the child named `name_hash` of `path` as a file.
    async fn tracks_file(
        &mut self,
        path: &RelativePath,
        name_hash: u64,
    ) -> Result<bool, InfoError> {
        let Some((node, flags)) = self.find(path, name_hash, false).await? else {
            return Ok(false);
        };
        self.tracks(node, flags).await
    }

    /// The directory the measured tree holds and tracks at the child named `name_hash` of `path`,
    /// `None` where it holds a file or nothing there, or does not track what it holds.
    async fn child_directory(
        &mut self,
        path: &RelativePath,
        name_hash: u64,
        child_path_len: usize,
    ) -> Result<Option<HeldAncestor>, InfoError> {
        let Some((node, flags)) = self.find(path, name_hash, true).await? else {
            return Ok(None);
        };
        if !self.tracks(node, flags).await? {
            return Ok(None);
        }
        let Self::Read(Some(directory)) = &*self else {
            return Ok(None);
        };
        Ok(Some(HeldAncestor {
            repository: directory.repository.clone(),
            state: directory.state.clone(),
            node,
            path_len: child_path_len,
        }))
    }

    /// Whether the read directory's tree tracks its child `node`, carrying `flags`.
    async fn tracks(&self, node: NodeID, flags: NodeFlags) -> Result<bool, InfoError> {
        let Self::Read(Some(directory)) = self else {
            return Ok(false);
        };
        directory
            .state
            .tracks(&directory.repository, node, flags)
            .await
            .forward_any::<InfoError>("reading the revision the measured tree was built on")
    }

    /// The nearest directory the walk has found at or above `path`, the directory it lists, which
    /// the walk below a child of it starts from.
    fn ancestor(&self, path: &RelativePath) -> Option<HeldAncestor> {
        match self {
            Self::Unread(ancestor) => ancestor.clone(),
            Self::Read(Some(directory)) => Some(HeldAncestor {
                repository: directory.repository.clone(),
                state: directory.state.clone(),
                node: directory.node,
                path_len: path.as_str().len(),
            }),
            Self::Read(None) => None,
        }
    }
}

/// The directory the measured tree holds at `path`, found below `ancestor` as the lock commands
/// find a path, through any link on the way, and its children: a link mount there reads as the
/// directory it mounts. `None` where the tree holds a file or nothing there, or `ancestor` is
/// `None`.
async fn read_held_directory(
    path: &RelativePath,
    ancestor: Option<HeldAncestor>,
) -> Result<Option<HeldDirectory>, InfoError> {
    let Some(ancestor) = ancestor else {
        return Ok(None);
    };
    let (repository, state, node) = if ancestor.is_at(path) {
        (ancestor.repository, ancestor.state, ancestor.node)
    } else {
        let below = path.as_str()[ancestor.path_len..].trim_start_matches('/');
        let Some(found) = absent_unless_refused::<_, _, InfoError>(
            ancestor
                .state
                .locate_node_below(ancestor.repository.clone(), ancestor.node, below)
                .await,
            "finding a directory of the measured tree",
        )?
        else {
            return Ok(None);
        };
        let (node, (repository, state)) = found
            .held((ancestor.repository, ancestor.state))
            .into_parts();
        (repository, state, node)
    };
    let held = state
        .node(repository.clone(), node)
        .await
        .forward::<InfoError>("reading a directory of the measured tree")?;
    let (repository, state, node) = if held.is_link() {
        let Some(mounted) = open_mount(&repository, &held).await? else {
            return Ok(None);
        };
        mounted
    } else if held.is_file() {
        return Ok(None);
    } else {
        (repository, state, node)
    };
    let children = read_held_children(&state, &repository, node).await?;
    Ok(Some(HeldDirectory {
        repository,
        state,
        node,
        children,
    }))
}

/// The repository, revision state and directory node the link node `link` mounts, `None` where the
/// caller may not read the link.
async fn open_mount(
    repository: &Arc<RepositoryContext>,
    link: &Node,
) -> Result<Option<(Arc<RepositoryContext>, Arc<State>, NodeID)>, InfoError> {
    let mounted = link.linked_node();
    if !repository.can_read_link(mounted.repository) {
        return Ok(None);
    }
    let (repository, state) = mounted
        .open(repository)
        .await
        .forward::<InfoError>("reading the revision a link mounts")?;
    Ok(Some((repository, state, mounted.node)))
}

/// A node a measure walks, with the repository and tree holding it.
struct MeasuredNode {
    repository: Arc<RepositoryContext>,
    tree: InfoTree,
    node: Node,
    node_id: NodeID,
}

/// The directory the link node `link`, which `tree` of `repository` holds, mounts, in the linked
/// tree. `None` where the caller may not read the link.
///
/// Boxed: a cold path, which inline would sit in the future of every node a walk measures.
fn mount_of<'a>(
    repository: &'a Arc<RepositoryContext>,
    tree: &'a InfoTree,
    link: &'a Node,
) -> crate::BoxFuture<'a, Result<Option<MeasuredNode>, InfoError>> {
    Box::pin(async move {
        let Some((repository, state, node_id)) = open_mount(repository, link).await? else {
            return Ok(None);
        };
        let node = state
            .node(repository.clone(), node_id)
            .await
            .forward::<InfoError>("reading the directory a link mounts")?;
        Ok(Some(MeasuredNode {
            repository,
            tree: tree.linked(state),
            node,
            node_id,
        }))
    })
}

/// The children `state` holds below the directory `node`, sorted by name hash.
async fn read_held_children(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
) -> Result<Vec<(u64, NodeID, NodeFlags)>, InfoError> {
    let mut iter = StateNodeChildrenIterator::new(state.clone(), repository.clone(), node)
        .await
        .forward::<InfoError>("reading a directory of the revision")?;
    let mut children = Vec::new();
    while let Some((id, child)) = iter
        .next()
        .await
        .forward::<InfoError>("reading a directory of the revision")?
    {
        children.push((
            child.name_hash,
            id,
            NodeFlags::from_bits_retain(child.flags),
        ));
    }
    children.sort_unstable_by_key(|child| child.0);
    Ok(children)
}

/// The subtree walks a directory has in flight, each answering with what it measured.
type LocalSizeTasks = JoinSet<Result<u64, InfoError>>;

static LOCAL_SIZE_TASK_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();

/// Process-wide rather than per-walk: `file info` measures every path it was given at once, so a
/// budget owned by one walk would let a run fan out once for every path it names.
#[lore_macro::test_pub]
fn local_size_task_semaphore() -> &'static Arc<Semaphore> {
    LOCAL_SIZE_TASK_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_TREE_TASKS)))
}

/// Measures below the directory `path`, whose verdict is `states`, spawned while the budget allows
/// and walked inline once it does not, answering with what an inline walk measured and zero for one
/// left to a task.
///
/// Inline rather than a blocking acquire: a parent holds its permit until its children finish, so
/// waiting on one would wait on a descendant that cannot start.
async fn local_size_subtree_dispatch(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: &Arc<RepositoryContext>,
    path: RelativePath,
    states: FilterStates,
    held: Option<HeldAncestor>,
    tasks: &mut LocalSizeTasks,
) -> Result<u64, InfoError> {
    if let Ok(permit) = local_size_task_semaphore().clone().try_acquire_owned() {
        let operation = operation.clone();
        let repository = repository.clone();
        lore_spawn!(tasks, async move {
            let _permit = permit;
            local_size_below(operation, repository, path, states, held).await
        });
        return Ok(0);
    }
    local_size_below(operation.clone(), repository.clone(), path, states, held).await
}

/// What the working tree holds at `relative_path` adds to the local size, `info` being what it
/// holds there. A path holding nothing measures zero without the filter being asked about it.
///
/// `parent_states` is the filter verdict for the directory holding `relative_path`.
///
/// `held` is the nearest directory at or above `relative_path` the walk has found in the measured
/// tree, `None` where the tree holds nothing there. An entry the tree holds as the kind it is and
/// tracks passes the ignore slot. The tree is read only where the ignore rules would leave an entry
/// out, once for the directory holding it.
#[lore_macro::test_pub]
async fn calculate_local_size(
    operation: Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    relative_path: RelativePath,
    info: FileInfo,
    parent_states: FilterStates,
    held: Option<HeldAncestor>,
) -> Result<u64, InfoError> {
    if !info.exists() {
        return Ok(0);
    }
    if !info.is_dir() {
        return local_file_size(
            &repository,
            &relative_path,
            info.size(),
            parent_states,
            FilterMode::Full,
            || std::future::ready(Ok(false)),
        )
        .await;
    }
    if is_dot_directory(&relative_path) {
        return Ok(0);
    }
    let (states, excluded) = repository.filter.child_emit_excludes(
        parent_states,
        &relative_path,
        true,
        FilterMode::TRACKED.at(held.as_ref().is_some_and(|held| held.is_at(&relative_path))),
    );
    if excluded {
        return Ok(0);
    }
    local_size_below(operation, repository, relative_path, states, held).await
}

/// What the working tree holds below the directory `relative_path`, which the filter keeps, as
/// [`calculate_local_size`] measures it, `states` being the filter verdict there. Each entry is
/// measured by the listing that names it and stepped once from `states`, rather than folding the
/// whole path per entry.
fn local_size_below(
    operation: Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    relative_path: RelativePath,
    states: FilterStates,
    held: Option<HeldAncestor>,
) -> Pin<Box<dyn Future<Output = Result<u64, InfoError>> + Send>> {
    Box::pin(async move {
        let mut local_size = 0;
        let mut local_size_tasks = LocalSizeTasks::new();
        let mut list = operation
            .read_directory(&relative_path)
            .await
            .forward_any_with::<InfoError, _>(|| {
                format!("Failed to list directory: {relative_path}")
            })?;

        let mut children = HeldChildren::Unread(held);
        loop {
            let Some(entry) = list.next().await else {
                break;
            };
            let (child_path, info, name_hash) = {
                let item = entry.forward_any::<InfoError>("Unusable directory entry")?;
                (
                    relative_path.push_into_buf(item.name.as_str()).freeze(),
                    item.info,
                    item.name_hash,
                )
            };
            let mode = FilterMode::TRACKED.at(!children.holds_nothing());
            if !info.is_dir() {
                local_size += local_file_size(
                    &repository,
                    &child_path,
                    info.size(),
                    states,
                    mode,
                    async || children.tracks_file(&relative_path, name_hash).await,
                )
                .await?;
                continue;
            }
            if is_dot_directory(&child_path) {
                continue;
            }
            let (child_states, mut reason, asks) =
                repository
                    .filter
                    .child_untracked_reason(states, &child_path, true, mode);
            let mut child_held = None;
            if asks {
                child_held = children
                    .child_directory(&relative_path, name_hash, child_path.as_str().len())
                    .await?;
                if child_held.is_some() {
                    reason =
                        repository
                            .filter
                            .tracked_reason(child_states, &child_path, true, mode);
                }
            }
            if Filter::emit(&child_path, reason) {
                continue;
            }
            let child_held = child_held.or_else(|| children.ancestor(&relative_path));
            local_size += local_size_subtree_dispatch(
                &operation,
                &repository,
                child_path,
                child_states,
                child_held,
                &mut local_size_tasks,
            )
            .await?;
        }

        let mut failure: Option<InfoError> = None;
        while let Some(result) = local_size_tasks.join_next().await {
            let inner = result
                .internal("Internal task failure")
                .map_err(InfoError::from)
                .flatten();
            match inner {
                Ok(size) => {
                    local_size += size;
                }
                Err(err) => {
                    failure = failure.or(Some(err));
                }
            }
        }

        if let Some(err) = failure {
            return Err(err);
        }

        Ok(local_size)
    })
}

/// `parent_states` is the filter verdict for the directory holding
/// `relative_path`, which this walk steps once per node rather than folding the
/// whole path per node. A node asks the filter in `tree`'s mode, past the ignore slot where `tree`
/// tracks it, which is asked only where the ignore rules would leave the node out. A node staged
/// for delete adds nothing.
fn calculate_filtered_size_recurse(
    mut repository: Arc<RepositoryContext>,
    relative_path: RelativePath,
    mut tree: InfoTree,
    mut node: Node,
    mut node_id: NodeID,
    parent_states: FilterStates,
) -> Pin<Box<dyn Future<Output = Result<u64, InfoError>> + Send>> {
    Box::pin(async move {
        if node.is_staged_delete() {
            return Ok(0);
        }
        let (states, reason) = repository
            .filter
            .child_tracked_reason(
                parent_states,
                &relative_path,
                node.is_directory_or_link(),
                tree.mode,
                || {
                    tree.state.tracks(
                        &repository,
                        node_id,
                        NodeFlags::from_bits_retain(node.flags),
                    )
                },
            )
            .await
            .forward_any::<InfoError>("reading the revision the measured tree was built on")?;
        if Filter::emit(&relative_path, reason) {
            return Ok(0);
        }
        if node.is_file() {
            return Ok(node.size);
        }
        if node.is_link() {
            let Some(mounted) = mount_of(&repository, &tree, &node).await? else {
                return Ok(0);
            };
            MeasuredNode {
                repository,
                tree,
                node,
                node_id,
            } = mounted;
        }

        let mut filtered_size = 0;
        let mut filtered_size_tasks = JoinSet::new();

        let mut failure: Option<InfoError> = None;
        let mut child_iter = node.child();
        let mut cycle = SiblingCycleGuard::new(node_id);
        while let Some(child) = child_iter {
            let repository = repository.clone();
            let tree = tree.clone();
            let relative_path = relative_path.clone();
            let child_node = match tree.state.node(repository.clone(), child).await {
                Ok(child_node) => child_node,
                Err(err) => {
                    failure = Some(forward_refusal_or(err, "reading a node block", |err| {
                        InfoError::internal_with_context(
                            err,
                            "Failed to calculate filtered size, encountered an invalid node",
                        )
                    }));
                    break;
                }
            };
            if let Err(err) = child_node
                .walk_step(child, node_id, &mut cycle)
                .forward::<InfoError>("Failed to calculate filtered size, invalid node hierarchy")
            {
                failure = Some(err);
                break;
            }
            let sibling = child_node.sibling();
            lore_spawn!(filtered_size_tasks, async move {
                let Some(name) = tree
                    .state
                    .node_name_ref_or_skip(repository.clone(), child)
                    .await
                    .forward::<InfoError>(
                        "Failed to calculate filtered size, encountered an invalid node",
                    )?
                else {
                    return Ok(0);
                };
                let relative_path = relative_path.push_into_buf(name).freeze();
                calculate_filtered_size_recurse(
                    repository,
                    relative_path,
                    tree,
                    child_node,
                    child,
                    states,
                )
                .await
            });

            child_iter = sibling;
        }

        while let Some(result) = filtered_size_tasks.join_next().await {
            let inner = result
                .internal("Internal task failure")
                .map_err(InfoError::from)
                .flatten();
            match inner {
                Ok(size) => {
                    filtered_size += size;
                }
                Err(err) => {
                    failure = failure.or(Some(err));
                }
            }
        }

        if let Some(err) = failure {
            return Err(err);
        }

        Ok(filtered_size)
    })
}
