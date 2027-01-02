// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod add;
pub mod list;
#[cfg(not(feature = "test-util"))]
mod lists;
#[cfg(feature = "test-util")]
pub mod lists;
#[cfg(not(feature = "test-util"))]
pub(crate) mod merge;
#[cfg(feature = "test-util")]
pub mod merge;
pub mod remove;
pub mod resolve;

use std::sync::Arc;

pub use add::resolve_path;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use lore_error_set::prelude::*;
use lore_storage::ReadOptions;
use lore_storage::WriteOptions;
use lore_storage::write_tracker::WriteTracker;
use serde::Serialize;

use crate::errors::*;
use crate::immutable;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::Context;
use crate::metadata::Metadata;
use crate::metadata::MetadataType;
use crate::metadata::find::file_node;
use crate::node;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::state::State;

/// Metadata key for forward dependencies (what this file depends on).
pub const DEPENDENCIES_KEY: &str = "dependencies";

/// Metadata key for back-references (what depends on this file).
pub const DEPENDENTS_KEY: &str = "dependents";

/// Dependency blobs at or below this size are stored directly in the
/// metadata buffer. Above this size, they are written to the immutable
/// store and an [`Address`] is stored instead.
pub const DEPENDENCY_INLINE_THRESHOLD: usize = 8192;

/// Absolute upper bound for a dependency blob loaded from the immutable
/// store. Caps how large a response the deserializer will materialize so a
/// hostile or corrupt blob can't trigger a multi-gigabyte allocation.
pub const DEPENDENCY_BLOB_MAX_SIZE: usize = 64 * 1024 * 1024;

#[lore_macro::test_pub]
const MAGIC: u32 = 0x66646570; // "fdep"
#[lore_macro::test_pub]
const VERSION: u32 = 1;
#[lore_macro::test_pub]
const HEADER_SIZE: usize = 16; // magic(4) + version(4) + entry_count(4) + reserved(4)

#[error_set]
pub enum DependencyError {
    Cancelled,
    LinkPinsDiverge,
    FileNotFound,
    InvalidArguments,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    WriteRequired,
    Oversized,
    InvalidPath,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    InvalidNodeHierarchy,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotSupported,
    RevisionNotFound,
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

// --- Event data structs ---

/// Event data reported at the start of adding file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyAddBeginEventData {
    /// Number of source files being processed.
    pub path_count: u64,
    /// Number of dependency edges being added.
    pub dependency_count: u64,
}

/// Event data reported for each dependency edge being added.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyAddEntryEventData {
    /// Path of the source file that gains the dependency.
    pub path: LoreString,
    /// Path of the file being depended on.
    pub dependency: LoreString,
    /// Tags applied to this dependency edge.
    pub tags: LoreArray<LoreString>,
}

/// Event data reported at the end of adding file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyAddEndEventData {
    /// Number of dependency edges that were added.
    pub added_count: u64,
}

/// Event data reported at the start of removing file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyRemoveBeginEventData {
    /// Number of source files being processed.
    pub path_count: u64,
    /// Number of dependency edges being removed.
    pub dependency_count: u64,
}

/// Event data reported for each dependency edge being removed.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyRemoveEntryEventData {
    /// Path of the source file that loses the dependency.
    pub path: LoreString,
    /// Path of the file that was depended on.
    pub dependency: LoreString,
    /// Tags on the dependency edge being removed.
    pub tags: LoreArray<LoreString>,
}

/// Event data reported at the end of removing file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyRemoveEndEventData {
    /// Number of dependency edges that were removed.
    pub removed_count: u64,
}

/// Event data reported at the start of listing file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyListBeginEventData {
    /// Number of files being listed.
    pub file_count: u64,
}

/// Event data reported at the start of listing a single file's dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyListFileEventData {
    /// Path of the file whose dependencies are being listed.
    pub path: LoreString,
    /// Number of dependency entries for this file.
    pub entry_count: u64,
}

/// Event data reported for each dependency entry in a listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyListEntryEventData {
    /// Path of the dependency.
    pub path: LoreString,
    /// Tags on this dependency edge.
    pub tags: LoreArray<LoreString>,
    /// Traversal depth, zero for a direct dependency.
    pub depth: u32,
}

/// Event data reported at the end of listing a single file's dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyListFileEndEventData {
    /// Path of the file whose dependencies were listed.
    pub path: LoreString,
}

/// Event data reported at the end of listing file dependencies.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDependencyListEndEventData {
    /// Total number of dependency entries that were listed.
    pub total_entry_count: u64,
}

/// Event data reported at the start of dependency resolution.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreDependencyResolveBeginEventData {
    /// Number of root files resolution starts from.
    pub root_count: u64,
}

/// Event data reported for each resolved dependency edge.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreDependencyResolveItemEventData {
    /// Path of the file the dependency comes from.
    pub source: LoreString,
    /// Path of the file the dependency points to.
    pub target: LoreString,
    /// Tags on this dependency edge.
    pub tags: LoreArray<LoreString>,
}

/// Event data reported at the end of dependency resolution.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreDependencyResolveEndEventData {
    /// Number of dependency edges that were resolved.
    pub resolved_count: u64,
}

/// A single dependency relationship to another file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyEntry {
    /// Target node ID within the repository.
    pub node: NodeID,
    /// Application-defined tags categorizing this dependency.
    /// Sorted lexicographically for deterministic serialization.
    /// Uses `Box<str>` instead of `String` to save 8 bytes per tag —
    /// tags are immutable after construction so the extra capacity
    /// field of `String` would be wasted.
    pub tags: Vec<Box<str>>,
}

impl DependencyEntry {
    /// Returns `true` if this entry matches the given tag filter.
    /// An empty filter matches all entries. A non-empty filter matches
    /// if the entry has at least one tag present in the filter.
    pub fn matches_tags<T: AsRef<str>>(&self, filter: &[T]) -> bool {
        filter.is_empty()
            || filter
                .iter()
                .any(|t| self.tags.iter().any(|et| et.as_ref() == t.as_ref()))
    }
}

impl PartialOrd for DependencyEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DependencyEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.node.cmp(&other.node)
    }
}

/// Complete dependency data for a file, serialized as a `DependencyBlob`.
///
/// Entries are sorted by node ID for binary search during lookups.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DependencyData {
    pub entries: Vec<DependencyEntry>,
}

impl DependencyData {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Add a dependency on `node` with the given `tags`, merging tags if the
    /// node already exists.
    pub fn add(&mut self, node: NodeID, tags: &[&str]) {
        match self.entries.binary_search_by_key(&node, |e| e.node) {
            Ok(idx) => {
                let entry = &mut self.entries[idx];
                for &tag in tags {
                    if let Err(pos) = entry.tags.binary_search_by(|t| t.as_ref().cmp(tag)) {
                        entry.tags.insert(pos, tag.into());
                    }
                }
            }
            Err(idx) => {
                let mut sorted_tags: Vec<Box<str>> = tags.iter().map(|&t| t.into()).collect();
                sorted_tags.sort();
                sorted_tags.dedup();
                self.entries.insert(
                    idx,
                    DependencyEntry {
                        node,
                        tags: sorted_tags,
                    },
                );
            }
        }
    }

    /// Remove a dependency on `node`. If `tags` is non-empty, only those tags
    /// are removed; the entry is removed entirely when no tags remain. If
    /// `tags` is empty, the entire entry is removed regardless of its tags.
    ///
    /// Returns `true` if the entry was fully removed.
    pub fn remove(&mut self, node: NodeID, tags: &[&str]) -> bool {
        let Ok(idx) = self.entries.binary_search_by_key(&node, |e| e.node) else {
            return false;
        };

        if tags.is_empty() {
            self.entries.remove(idx);
            return true;
        }

        let entry = &mut self.entries[idx];
        entry.tags.retain(|t| !tags.contains(&t.as_ref()));

        if entry.tags.is_empty() {
            self.entries.remove(idx);
            true
        } else {
            false
        }
    }

    /// Returns `true` if a dependency on `node` exists.
    pub fn contains(&self, node: NodeID) -> bool {
        self.entries.binary_search_by_key(&node, |e| e.node).is_ok()
    }

    /// Returns `true` if a dependency on `node` exists with the given `tag`.
    pub fn contains_tag(&self, node: NodeID, tag: &str) -> bool {
        match self.entries.binary_search_by_key(&node, |e| e.node) {
            Ok(idx) => self.entries[idx].tags.iter().any(|t| t.as_ref() == tag),
            Err(_) => false,
        }
    }

    /// Returns the entry for `node`, if it exists.
    pub fn get(&self, node: NodeID) -> Option<&DependencyEntry> {
        self.entries
            .binary_search_by_key(&node, |e| e.node)
            .ok()
            .map(|idx| &self.entries[idx])
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &DependencyEntry> {
        self.entries.iter()
    }

    /// Serialize to the `DependencyBlob` binary format.
    pub fn serialize(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(self.serialized_size());

        buf.put_u32_le(MAGIC);
        buf.put_u32_le(VERSION);
        buf.put_u32_le(self.entries.len() as u32);
        buf.put_u32_le(0); // reserved

        for entry in &self.entries {
            buf.put_u32_le(entry.node);
            buf.put_u16_le(entry.tags.len() as u16);
            buf.put_u16_le(0); // reserved

            for tag in &entry.tags {
                let tag_bytes = tag.as_bytes();
                buf.put_u16_le(tag_bytes.len() as u16);
                buf.put_slice(tag_bytes);
                // Pad to 2-byte alignment
                if !tag_bytes.len().is_multiple_of(2) {
                    buf.put_u8(0);
                }
            }
        }

        buf.freeze()
    }

    /// Deserialize from a `DependencyBlob` byte buffer.
    pub fn deserialize(buffer: &[u8]) -> Result<Self, Traced<Internal>> {
        if buffer.len() < HEADER_SIZE {
            return Err(Internal::msg("dependency blob too short").into());
        }

        let magic = u32::from_le_bytes(
            <[u8; 4]>::try_from(&buffer[0..4]).internal("dependency blob too short")?,
        );
        if magic != MAGIC {
            return Err(Internal::msg("dependency blob bad magic").into());
        }

        let version = u32::from_le_bytes(
            <[u8; 4]>::try_from(&buffer[4..8]).internal("dependency blob too short")?,
        );
        if version != VERSION {
            return Err(Internal::msg("dependency blob unsupported version").into());
        }

        let entry_count = u32::from_le_bytes(
            <[u8; 4]>::try_from(&buffer[8..12]).internal("dependency blob too short")?,
        ) as usize;

        // Bound entry_count by what the buffer can physically hold before
        // allocating. Each entry requires at least 8 bytes (node_id + tag_count
        // + reserved); a hostile or corrupt blob that declares a huge count
        // would otherwise trigger a `Vec::with_capacity` allocation in the
        // tens of gigabytes.
        const MIN_ENTRY_BYTES: usize = 8;
        let max_entries = buffer.len().saturating_sub(HEADER_SIZE) / MIN_ENTRY_BYTES;
        if entry_count > max_entries {
            return Err(
                Internal::msg("dependency blob entry_count exceeds what buffer can hold").into(),
            );
        }

        let mut offset = HEADER_SIZE;
        let mut entries = Vec::with_capacity(entry_count);

        for _ in 0..entry_count {
            // Each entry needs at least node_id(4) + tag_count(2) + reserved(2) = 8 bytes
            if offset + 8 > buffer.len() {
                return Err(Internal::msg("dependency blob truncated entry").into());
            }

            let node_id = u32::from_le_bytes(
                <[u8; 4]>::try_from(&buffer[offset..offset + 4])
                    .internal("dependency blob truncated entry")?,
            );
            offset += 4;

            let tag_count = u16::from_le_bytes(
                <[u8; 2]>::try_from(&buffer[offset..offset + 2])
                    .internal("dependency blob truncated entry")?,
            ) as usize;
            offset += 4; // tag_count(2) + reserved(2)

            // Bound tag_count by what the remaining buffer can physically
            // hold before allocating. Each tag requires at least 2 bytes
            // (the length prefix, even for a zero-byte tag); without this,
            // a small blob that declares tag_count = 65535 forces a ~1 MiB
            // transient Vec allocation per entry.
            if tag_count.saturating_mul(2) > buffer.len().saturating_sub(offset) {
                return Err(
                    Internal::msg("dependency blob tag_count exceeds remaining buffer").into(),
                );
            }

            let mut tags = Vec::with_capacity(tag_count);
            for _ in 0..tag_count {
                if offset + 2 > buffer.len() {
                    return Err(Internal::msg("dependency blob truncated tag").into());
                }

                let tag_length = u16::from_le_bytes(
                    <[u8; 2]>::try_from(&buffer[offset..offset + 2])
                        .internal("dependency blob truncated tag")?,
                ) as usize;
                offset += 2;

                if offset + tag_length > buffer.len() {
                    return Err(Internal::msg("dependency blob truncated tag data").into());
                }

                let tag_str = std::str::from_utf8(&buffer[offset..offset + tag_length])
                    .internal("dependency blob invalid UTF-8 in tag")?;
                tags.push(Box::from(tag_str));
                offset += tag_length;

                // Skip padding to 2-byte alignment
                if !tag_length.is_multiple_of(2) {
                    offset += 1;
                    if offset > buffer.len() {
                        return Err(Internal::msg("dependency blob truncated tag padding").into());
                    }
                }
            }

            entries.push(DependencyEntry {
                node: node_id,
                tags,
            });
        }

        Ok(DependencyData { entries })
    }

    /// Returns the exact byte count that [`serialize`](Self::serialize) will
    /// produce.
    fn serialized_size(&self) -> usize {
        let mut size = HEADER_SIZE;
        for entry in &self.entries {
            size += 8; // node_id(4) + tag_count(2) + reserved(2)
            for tag in &entry.tags {
                let tag_len = tag.len();
                // tag_length(2) + tag_data + optional padding byte
                size += 2 + tag_len + (tag_len & 1);
            }
        }
        size
    }
}

/// Load dependency data for a node from its file metadata.
///
/// Reads the `NodeFileMetadata` for the given node, deserializes the
/// `Metadata`, and extracts the dependency blob stored under `key`
/// ([`read_value`]).
///
/// Returns an empty `DependencyData` if the node has no metadata or
/// the key is not present.
pub async fn load_dependency_data(
    repository: Arc<RepositoryContext>,
    state: &State,
    node_id: NodeID,
    key: &str,
) -> Result<DependencyData, DependencyError> {
    let Some(metadata) = file_node(repository.clone(), state, node_id)
        .await
        .forward::<DependencyError>("loading file metadata")?
    else {
        return Ok(DependencyData::new());
    };
    let decode = |blob: &[u8]| Ok(DependencyData::deserialize(blob)?);
    let options = read_options(&repository, DEPENDENCY_BLOB_MAX_SIZE);
    let data = read_value(&repository, &metadata, key, options, decode).await?;
    Ok(data.unwrap_or_default())
}

/// What a read of metadata, or of a list, asks: it keeps what it fetches in the local store, and
/// refuses more than `most` bytes as `Oversized`, reading none of it.
fn read_options(repository: &RepositoryContext, most: usize) -> ReadOptions {
    immutable::read_options_from_repository(repository)
        .with_cache()
        .with_max_content_size(most as u64)
}

/// What `decode` makes of the value `metadata` holds under `key`, stored inline
/// (`MetadataType::Binary`) or in the immutable store (`MetadataType::Address`), `None` where it
/// holds none. Reads one in the immutable store with `options` ([`read_options`]).
async fn read_value<T>(
    repository: &Arc<RepositoryContext>,
    metadata: &Metadata,
    key: &str,
    options: ReadOptions,
    decode: impl FnOnce(&[u8]) -> Result<T, DependencyError>,
) -> Result<Option<T>, DependencyError> {
    let Some((value_bytes, metadata_type)) = metadata
        .find_typed(key)
        .forward_any::<DependencyError>("reading dependency metadata key")?
    else {
        return Ok(None);
    };

    match metadata_type {
        MetadataType::Binary => decode(value_bytes).map(Some),
        MetadataType::Address => {
            let address = Metadata::to_address(value_bytes)
                .forward::<DependencyError>("parsing dependency address")?;
            let blob = immutable::read(repository.clone(), address, None, options)
                .await
                .forward::<DependencyError>("reading dependency blob from immutable store")?;
            decode(&blob).map(Some)
        }
        _ => Err(Internal::msg("unexpected metadata type for dependency key").into()),
    }
}

/// Sets the dependency list `metadata` holds under `key` to `data` ([`write_value`]). An empty
/// `data` removes the key.
///
/// Refuses a list above [`DEPENDENCY_BLOB_MAX_SIZE`] as `InvalidArguments`:
/// [`load_dependency_data`] reads none that large back.
async fn write_list(
    repository: &Arc<RepositoryContext>,
    metadata: &mut Metadata,
    key: &str,
    data: &DependencyData,
    writes: Option<Arc<WriteTracker>>,
) -> Result<(), DependencyError> {
    if data.is_empty() {
        metadata.remove_key(key);
        return Ok(());
    }

    let serialized_size = data.serialized_size();
    if serialized_size > DEPENDENCY_BLOB_MAX_SIZE {
        return Err(DependencyError::from(lore_base::error::InvalidArguments {
            reason: format!(
                "dependency blob for key {key} is {serialized_size} bytes, exceeds DEPENDENCY_BLOB_MAX_SIZE ({DEPENDENCY_BLOB_MAX_SIZE})"
            ),
        }));
    }
    let options = immutable::write_options_from_repository(repository.clone());
    write_value(
        repository,
        metadata,
        (key, data.serialize()),
        options.with_local_cache_priority(),
        writes,
    )
    .await
}

/// Sets the value `metadata` holds under `key` to `value`: inline (`MetadataType::Binary`) at or
/// below [`DEPENDENCY_INLINE_THRESHOLD`], and above it, or where `metadata` has no room for it, in
/// the immutable store with its `Address` as the value (`MetadataType::Address`), by a write with
/// `options` that `writes` tracks where it is given.
async fn write_value(
    repository: &Arc<RepositoryContext>,
    metadata: &mut Metadata,
    (key, value): (&str, Bytes),
    options: WriteOptions,
    writes: Option<Arc<WriteTracker>>,
) -> Result<(), DependencyError> {
    if value.len() <= DEPENDENCY_INLINE_THRESHOLD {
        metadata
            .set_binary(key, &value)
            .forward::<DependencyError>("setting inline dependency blob")?;
        if metadata.check_size().is_ok() {
            return Ok(());
        }
    }
    let address = immutable::write_with_tracker(
        repository.clone(),
        Context::default(),
        value,
        options,
        writes,
    )
    .await
    .forward::<DependencyError>("writing dependency blob to immutable store")?;
    metadata
        .set_address(key, address)
        .forward::<DependencyError>("setting dependency address in metadata")
}

/// Store dependency data for a node in its file metadata.
///
/// Uses an optimistic locking loop to handle concurrent metadata
/// modifications. The dependency blob is stored as [`write_list`] stores it:
/// when `data` is empty, the metadata key is removed entirely.
pub async fn store_dependency_data(
    repository: Arc<RepositoryContext>,
    state: &State,
    node_id: NodeID,
    key: &str,
    data: &DependencyData,
) -> Result<(), DependencyError> {
    let metadata_node = node::node_to_file_metadata(node_id);
    let metadata_block_index = NodeFileMetadataBlock::index(metadata_node);
    let metadata_node_index = NodeFileMetadata::index(metadata_node);

    let metadata_block = state
        .block_file_metadata(repository.clone(), metadata_block_index)
        .await
        .forward::<DependencyError>("loading metadata block for store")?;

    loop {
        let metadata_hash = {
            let block_reader = metadata_block.read();
            block_reader.node(metadata_node_index).metadata
        };

        let mut metadata = if metadata_hash.is_zero() {
            Metadata::new()
        } else {
            Metadata::deserialize(repository.clone(), metadata_hash)
                .await
                .forward::<DependencyError>("deserializing metadata for store")?
        };

        write_list(&repository, &mut metadata, key, data, None).await?;

        let metadata_hash_updated = metadata
            .serialize(repository.clone())
            .await
            .forward::<DependencyError>("serializing metadata")?;

        let dirtied = {
            let mut block_writer = metadata_block.write();
            let node = block_writer.node(metadata_node_index);

            if node.metadata != metadata_hash {
                continue;
            }

            if node.metadata != metadata_hash_updated {
                node.metadata = metadata_hash_updated;
                block_writer.mark_dirty()
            } else {
                false
            }
        };

        if dirtied {
            state.block_file_metadata_modified(metadata_block, metadata_block_index);
        }

        break;
    }

    Ok(())
}
