// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod branch;
pub mod clear;
pub mod find;
pub mod get;
pub mod list;
pub mod repository;
pub mod set;

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use bytes::BytesMut;
use futures::FutureExt;
use futures::future::Either;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_error_set::prelude::*;
use lore_storage::ContentSource;
use lore_storage::ReadOptions;
use zerocopy::IntoBytes;

use crate::errors::*;
use crate::fs::filesystem_provider::with_read_operation;
use crate::immutable;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::Address;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore::Hash;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::state::State;
use crate::util::path::RelativePath;
use crate::util::path::is_path_inside_repository;
use crate::util::path::make_absolute;

/// Maximum serialized metadata blob size. Metadata is loaded fully into memory
/// at deserialize time; callers needing to attach larger data should store it
/// as a separate immutable blob and reference it via an [`Address`] or [`Hash`]
/// value in the metadata.
///
/// A single entry larger than this is refused when it is set, since no amount of
/// removing other keys could make it fit. The total is checked by
/// [`Metadata::check_size`], which every serialize calls.
pub const METADATA_MAX_SIZE: usize = 1024 * 1024;

#[error_set]
pub enum MetadataErrors {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    FileNotFound,
    Oversized,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    WriteRequired,
    InvalidPath,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    InvalidNodeHierarchy,
    RevisionNotFound,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotSupported,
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

/// Commit message ([`MetadataType::String`])
pub const MESSAGE: &str = "message";
/// Timestamp when revision was committed (`u64`)
pub const TIMESTAMP: &str = "timestamp";
/// Origin of the work in the revision ([`MetadataType::String`]). Set by the
/// caller or carried by an inherit list; a commit fills it only when unset.
pub const CREATED_BY: &str = "created-by";
/// Who put the revision into the chain ([`MetadataType::String`]): the committer,
/// unless the metadata entries the commit is given set it. Never inheritable.
pub const COMMITTED_BY: &str = "committed-by";
/// Reviewer(s) of the revision ([`MetadataType::String`])
pub const REVIEWED_BY: &str = "reviewed-by";
/// Merger of the revision ([`MetadataType::String`])
pub const MERGED_BY: &str = "merged-by";
/// Originating branch ID ([`MetadataType::Context`])
pub const BRANCH: &str = "branch";
/// Associated P4 changelist ([`MetadataType::String`])
pub const P4_CHANGELIST: &str = "p4-changelist";
/// Originating restored revision ([`MetadataType::Hash`])
pub const RESTORED_FROM: &str = "restored-from";
/// Originating cherry-picked revision ([`MetadataType::Hash`])
pub const CHERRY_PICKED_FROM: &str = "cherry-picked-from";
/// Originating reverted revision ([`MetadataType::Hash`])
pub const REVERTED_FROM: &str = "reverted-from";
/// Change request ID of the revision ([`MetadataType::String`])
pub const CHANGE_REQUEST: &str = "change-request";
/// Indicates the revision was created by a fast-forward merge ([`MetadataType::Numeric`])
pub const FAST_FORWARD_MERGE: &str = "fast-forward-merge";

/// Keys describing the operation that creates a revision rather than the work
/// it records, written by that operation.
///
/// Never inheritable, so [`MetadataInherit::All`] cannot forward the attribution
/// an inherit list exists to govern.
pub const RESERVED_STAMP: [&str; 5] = [MESSAGE, TIMESTAMP, BRANCH, COMMITTED_BY, MERGED_BY];

/// Keys recording an operation the new revision is not.
///
/// Never inheritable: a merge holding `cherry-picked-from` claims to be a
/// cherry-pick. Each is written by the operation that owns it, after the
/// inherit filter runs.
pub const RESERVED_ERASE: [&str; 4] = [
    CHERRY_PICKED_FROM,
    REVERTED_FROM,
    RESTORED_FROM,
    FAST_FORWARD_MERGE,
];

/// Uploads to the remote through `storage` the root of the metadata blob `metadata_hash`, which
/// holds `metadata`, where the remote lacks it, and every fragment of that blob and of the binary
/// values `metadata` holds, the fragments their lists name included, that the local store holds no
/// durable copy of and the remote lacks. The remote is asked in batches of at most
/// `max_query_batch` addresses, and the fragments are uploaded as a push uploads them
/// ([`crate::branch::push::push_fragments`]).
#[lore_macro::test_pub]
pub(crate) async fn upload_metadata_fragments<E: ErrorSet>(
    repository: &Arc<RepositoryContext>,
    storage: Arc<lore_transport::StorageSession>,
    max_query_batch: Option<usize>,
    metadata: &Metadata,
    metadata_hash: Hash,
) -> Result<(), E> {
    let root = Address {
        hash: metadata_hash,
        context: Context::default(),
    };
    let mut contents = metadata.address_values();
    contents.push(root);
    let mut fragments = crate::state::collect_new_content_fragments(repository.clone(), &contents)
        .await
        .forward_any::<E>("collecting the fragments of metadata")?;
    fragments.push(root);
    fragments.sort_unstable();
    fragments.dedup();

    let stats = crate::lore::execution_context().push_stats().clone();
    let missing =
        crate::branch::push::push_query(storage.clone(), fragments, max_query_batch, &stats)
            .await
            .forward_any::<E>("asking the remote for the fragments of metadata")?;
    crate::branch::push::push_fragments(
        repository.clone(),
        storage,
        missing,
        Arc::new(crate::branch::push::PushProgress::new(stats)),
    )
    .await
    .forward_any::<E>("uploading the fragments of metadata")
}

/// The address the file a user named as a binary metadata value was stored at.
///
/// A path inside the repository is read through an operation on it, so a virtual filesystem
/// answers for it, and the store reads it under that operation. One outside is read from the host
/// filesystem: a value is free to name a file the user never put in a repository at all. Only a
/// relative path needs a working tree to resolve against, so an absolute one is read from a
/// context holding none -- a server, an in-memory handle -- rather than refused.
///
/// Streamed from where it sits rather than read whole, so what a value may name is bounded by the
/// store and not by memory. Written under a zero context, so content that several revisions or
/// files name keeps one entry.
pub(crate) async fn store_binary_payload<E>(
    repository: &Arc<RepositoryContext>,
    value: &[u8],
) -> Result<Address, E>
where
    E: ErrorSet + From<InvalidArguments>,
{
    let user_path = String::from_utf8_lossy(value);

    let store = async |source: ContentSource<'static>| {
        immutable::write_from_file(
            repository.clone(),
            &source,
            Context::default(),
            immutable::write_options_from_repository(repository.clone()),
        )
        .await
        .map(|(address, _size)| address)
        .forward_any::<E>("Failed to store the binary metadata payload")
    };

    let repository_path = if Path::new(user_path.as_ref()).is_absolute() {
        repository.path()
    } else {
        Some(repository.require_path()?)
    };

    if let Some(repository_path) =
        repository_path.filter(|root| is_path_inside_repository(root, &user_path))
    {
        let path = RelativePath::new_from_user_path(repository_path, &user_path)
            .forward_any::<E>("Failed to resolve the binary metadata path")?;
        return with_read_operation(repository.file_system(), async |operation| {
            let source = operation
                .content_source(&path)
                .await
                .forward_any::<E>("naming the content of the binary metadata payload")?;
            store(source).await
        })
        .await;
    }

    let outside =
        make_absolute(&user_path).forward_any::<E>("Failed to resolve the binary metadata path")?;
    store(ContentSource::owned_file(outside)).await
}

/// The node the user path `path` names in `state`, refused where `path` is inside a link: a node
/// reached through a link is numbered in the linked tree, so `state` holds another file's metadata
/// under it.
pub(crate) async fn file_node_outside_links(
    state: &State,
    repository: &Arc<RepositoryContext>,
    path: &str,
) -> Result<NodeID, MetadataErrors> {
    let relative_path = RelativePath::new_from_user_path(repository.require_path()?, path)
        .forward_any::<MetadataErrors>("resolving user path")?;
    let found = state
        .locate_node(repository.clone(), relative_path.as_str())
        .await
        .map_matched_err("finding node", |m| match m {
            MatchedStateErrors::NodeNotFound(traced) => MetadataErrors::FileNotFound(
                FileNotFound {
                    resource: path.to_string(),
                }
                .chain_err(traced, "the revision does not hold the path"),
            ),
            other => other.forward::<MetadataErrors>("finding node"),
        })?;
    if !found.is_valid() {
        return Err(FileNotFound {
            resource: path.to_string(),
        }
        .into());
    }
    found.own_node().ok_or_else(|| {
        NotSupported {
            operation: format!("file metadata on `{relative_path}`, which is inside a link"),
        }
        .into()
    })
}

/// Which of a source revision's keys a merge or cherry-pick carries onto the
/// revision it creates, so the result reads as the integrated sum of the work
/// brought in.
///
/// Supplied per operation, since whether a key is a durable property of the work
/// or an assertion about one revision is not something its name reveals. The
/// default carries nothing.
#[derive(Clone, Debug)]
pub enum MetadataInherit {
    /// Carry only the named keys.
    Keys(Vec<String>),
    /// Carry every key the reserved sets above allow.
    All,
}

impl Default for MetadataInherit {
    fn default() -> Self {
        MetadataInherit::Keys(Vec::new())
    }
}

impl MetadataInherit {
    /// The sentinel key name selecting [`MetadataInherit::All`].
    pub const ALL: &'static str = "*";

    /// Build from caller-supplied key names. [`Self::ALL`] anywhere in `keys`
    /// selects [`MetadataInherit::All`].
    pub fn from_keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut names = Vec::new();
        for key in keys {
            let key = key.as_ref();
            if key == Self::ALL {
                return MetadataInherit::All;
            }
            names.push(key.to_string());
        }
        MetadataInherit::Keys(names)
    }

    /// Whether `key` survives onto the new revision.
    pub fn permits(&self, key: &str) -> bool {
        if RESERVED_STAMP.contains(&key) || RESERVED_ERASE.contains(&key) {
            return false;
        }
        match self {
            MetadataInherit::All => true,
            MetadataInherit::Keys(keys) => keys.iter().any(|named| named == key),
        }
    }

    /// Whether this carries nothing, the default.
    pub fn is_empty(&self) -> bool {
        matches!(self, MetadataInherit::Keys(keys) if keys.is_empty())
    }
}

/// Metadata a caller sets on the revision a commit or merge creates: the key, value and format at
/// each index form one entry, and an entry replaces what the revision holds under its key.
///
/// Holds only arrays of equal length and values that parse as their formats, as
/// [`Metadata::decode_to_value`] parses them, and no binary entry and no entry for the [`BRANCH`]
/// key, which revision lookups read. Each value is parsed once, when the entries are built. The
/// default sets nothing.
#[derive(Clone, Debug, Default)]
pub struct MetadataEntries {
    keys: LoreArray<LoreString>,
    values: LoreArray<LoreString>,
    parsed: Box<[ParsedValue]>,
}

impl MetadataEntries {
    /// Refuses arrays of different lengths, an entry for the [`BRANCH`] key, the binary format, and
    /// a value that does not parse as its format.
    pub fn new(
        keys: LoreArray<LoreString>,
        values: LoreArray<LoreString>,
        formats: LoreArray<MetadataType>,
    ) -> Result<Self, InvalidArguments> {
        if keys.len() != values.len() || keys.len() != formats.len() {
            return Err(InvalidArguments {
                reason: format!(
                    "metadata requires matching keys, values, and formats (got {} keys, {} values, {} formats)",
                    keys.len(),
                    values.len(),
                    formats.len()
                ),
            });
        }
        if keys.as_slice().iter().any(|key| key.as_str() == BRANCH) {
            return Err(InvalidArguments {
                reason: format!(
                    "the {BRANCH} metadata key is set by the command that creates the revision"
                ),
            });
        }
        if formats.as_slice().contains(&MetadataType::Binary) {
            return Err(InvalidArguments {
                reason: "binary metadata can't be set on the revision a commit or merge creates"
                    .into(),
            });
        }
        let parsed = keys
            .as_slice()
            .iter()
            .zip(values.as_slice())
            .zip(formats.as_slice())
            .map(|((key, value), format)| {
                ParsedValue::parse(value.as_str(), *format).map_err(|_invalid| InvalidArguments {
                    reason: format!("invalid {format:?} metadata value for {key}: {value}"),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            keys,
            values,
            parsed,
        })
    }

    /// Whether this sets nothing.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Writes each entry into `metadata`.
    pub fn write(&self, metadata: &mut Metadata) -> Result<(), MetadataError> {
        for ((key, value), parsed) in self
            .keys
            .as_slice()
            .iter()
            .zip(self.values.as_slice())
            .zip(&self.parsed)
        {
            metadata.set_typed(key.as_str(), parsed.bytes(value.as_str()), parsed.format())?;
        }
        Ok(())
    }
}

/// A metadata value parsed from the text a caller gives for its format. A string or binary value
/// is the text itself.
#[derive(Clone, Copy, Debug)]
enum ParsedValue {
    String,
    Binary,
    Numeric([u8; 8]),
    Boolean(u8),
    Address(Address),
    Hash(Hash),
    Context(Context),
}

impl ParsedValue {
    /// Parses `text` as `format`. A Boolean value is `true`, `1`, `yes` or `on`, or `false`, `0`,
    /// `no` or `off`, in any case.
    fn parse(text: &str, format: MetadataType) -> Result<Self, MetadataError> {
        let any_of = |words: [&str; 4]| words.iter().any(|word| text.eq_ignore_ascii_case(word));
        Ok(match format {
            MetadataType::String => Self::String,
            MetadataType::Binary => Self::Binary,
            MetadataType::Numeric => Self::Numeric(
                text.parse::<u64>()
                    .map_err(|_parse_err| MetadataError::internal("invalid numeric value"))?
                    .to_le_bytes(),
            ),
            MetadataType::Boolean if any_of(["true", "1", "yes", "on"]) => Self::Boolean(1),
            MetadataType::Boolean if any_of(["false", "0", "no", "off"]) => Self::Boolean(0),
            MetadataType::Boolean => return Err(MetadataError::internal("invalid boolean value")),
            MetadataType::Address => Self::Address(
                Address::from_str(text)
                    .map_err(|_parse_err| MetadataError::internal("invalid address value"))?,
            ),
            MetadataType::Hash => Self::Hash(
                Hash::from_str(text)
                    .map_err(|_parse_err| MetadataError::internal("invalid hash value"))?,
            ),
            MetadataType::Context => Self::Context(
                Context::from_str(text)
                    .map_err(|_parse_err| MetadataError::internal("invalid context value"))?,
            ),
        })
    }

    /// The format of the value.
    fn format(&self) -> MetadataType {
        match self {
            Self::String => MetadataType::String,
            Self::Binary => MetadataType::Binary,
            Self::Numeric(_) => MetadataType::Numeric,
            Self::Boolean(_) => MetadataType::Boolean,
            Self::Address(_) => MetadataType::Address,
            Self::Hash(_) => MetadataType::Hash,
            Self::Context(_) => MetadataType::Context,
        }
    }

    /// The bytes a metadata buffer stores for the value parsed from `text`.
    fn bytes<'a>(&'a self, text: &'a str) -> &'a [u8] {
        match self {
            Self::String | Self::Binary => text.as_bytes(),
            Self::Numeric(bytes) => bytes,
            Self::Boolean(byte) => std::slice::from_ref(byte),
            Self::Address(address) => address.as_bytes(),
            Self::Hash(hash) => hash.as_bytes(),
            Self::Context(context) => context.as_bytes(),
        }
    }
}

#[error_set]
pub enum MetadataError {
    Cancelled,
    InvalidArguments,
    FileNotFound,
    Oversized,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    WriteRequired,
    InvalidPath,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    SlowDown,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotSupported,
}

/// A set of keyed values, held as the buffer it is stored as. What it describes
/// is up to whoever attached it — a revision, a branch, a repository, a file.
///
/// The buffer's entry chain always stays inside it: one built here is written
/// that way, and one read from the store is checked by [`Self::check_buffer`]
/// before anything reads it. The accessors walk the chain with raw pointers and
/// trust the stored lengths on the strength of that.
#[lore_macro::test_pub]
#[derive(Debug)]
pub struct Metadata {
    buffer: BytesMut,
}

/// The kind of a stored value, under the storage layer's name for it. The same
/// type the API surface carries, not a parallel one, so the tag a caller passes
/// and the tag written into the buffer cannot disagree.
pub use crate::interface::LoreMetadataType as MetadataType;

/// A key's value and type as [`Metadata::find_typed`] reads it, `None` where the metadata doesn't
/// hold the key.
pub type TypedEntry<'a> = Result<Option<(&'a [u8], MetadataType)>, MetadataError>;

impl TryFrom<u32> for MetadataType {
    type Error = MetadataError;

    /// Read a tag back out of a metadata buffer.
    ///
    /// A tag this does not recognize is refused rather than coerced to a
    /// default: the buffer was written by something that disagrees with this
    /// build about what the tag means, and guessing would hand the caller a
    /// value of the wrong type instead of telling it the metadata is unreadable.
    fn try_from(tag: u32) -> Result<Self, Self::Error> {
        const ADDRESS: u32 = MetadataType::Address as u32;
        const BOOLEAN: u32 = MetadataType::Boolean as u32;
        const CONTEXT: u32 = MetadataType::Context as u32;
        const HASH: u32 = MetadataType::Hash as u32;
        const NUMERIC: u32 = MetadataType::Numeric as u32;
        const STRING: u32 = MetadataType::String as u32;
        const BINARY: u32 = MetadataType::Binary as u32;

        match tag {
            ADDRESS => Ok(MetadataType::Address),
            BOOLEAN => Ok(MetadataType::Boolean),
            CONTEXT => Ok(MetadataType::Context),
            HASH => Ok(MetadataType::Hash),
            NUMERIC => Ok(MetadataType::Numeric),
            STRING => Ok(MetadataType::String),
            BINARY => Ok(MetadataType::Binary),
            _ => Err(MetadataError::internal("unknown metadata value type")),
        }
    }
}

/// Header at the start of a serialized metadata blob.
#[repr(C)]
pub struct MetadataHeader {
    /// Identifier marking the buffer as metadata.
    pub magic: u32,
    /// Format version of the metadata layout.
    pub version: u32,
}

const MAGIC: u32 = 0x6D657461; // 'meta'
const VERSION: u32 = 1;

/// Metadata item
#[repr(C)]
struct MetadataItem {
    /// Length of key data
    key_length: u32,
    /// Length of value data
    value_length: u32,
    /// Type of value data
    value_type: u32,
    // Followed by the key data, then the value data
}

static DEFAULT_METADATA_CAPACITY: usize = if FRAGMENT_SIZE_THRESHOLD > 64 * 1024 {
    64 * 1024
} else {
    FRAGMENT_SIZE_THRESHOLD
};

impl Clone for Metadata {
    fn clone(&self) -> Self {
        Metadata::new_with_buffer(self.buffer.clone())
    }

    fn clone_from(&mut self, source: &Self) {
        self.buffer = source.buffer.clone();
    }
}

impl Default for Metadata {
    fn default() -> Self {
        Self::new()
    }
}

impl Metadata {
    /// Size of [`MetadataHeader`] at the start of the buffer.
    #[lore_macro::test_pub]
    const HEADER_SIZE: usize = std::mem::size_of::<u32>() * 2;
    /// Size of the [`MetadataItem`] header preceding each entry's bytes.
    #[lore_macro::test_pub]
    const ITEM_SIZE: usize = std::mem::size_of::<u32>() * 3;
    /// The bytes of a key held more than once that the refusal of [`Self::check_unique_keys`]
    /// names.
    const KEY_SHOWN: usize = 64;

    pub fn new() -> Self {
        Self {
            buffer: BytesMut::with_capacity(DEFAULT_METADATA_CAPACITY),
        }
    }

    /// Metadata with no entry and no memory reserved for one, for a reader.
    pub(crate) fn empty() -> Self {
        Self::new_with_buffer(BytesMut::new())
    }

    fn new_with_buffer(buffer: BytesMut) -> Self {
        Self { buffer }
    }

    /// Read a stored metadata blob as [`Self::deserialize_with`] does, with the read options of
    /// `repository` and the cache on.
    ///
    /// Returns the future of [`Self::deserialize_with`], without a future of its own.
    #[inline]
    pub fn deserialize(
        repository: Arc<RepositoryContext>,
        hash: Hash,
    ) -> impl Future<Output = Result<Self, MetadataError>> {
        let options = immutable::read_options_from_repository(&repository).with_cache();
        Self::deserialize_with(repository, hash, options)
    }

    /// Read a stored metadata blob with `options`, refusing one larger than
    /// [`METADATA_MAX_SIZE`] and checking it with [`Self::from_stored`].
    ///
    /// Returns the read's future, built at the call, with the check mapped onto its output, so it
    /// holds nothing beside the read.
    #[inline]
    pub fn deserialize_with(
        repository: Arc<RepositoryContext>,
        hash: Hash,
        options: ReadOptions,
    ) -> impl Future<Output = Result<Self, MetadataError>> {
        Self::read_stored(repository, hash, options).map(|read| -> Result<Self, MetadataError> {
            Self::from_stored(read.forward::<MetadataError>("reading metadata")?)
        })
    }

    /// [`Self::deserialize_with`], keeping a failed read apart from bytes that aren't metadata:
    /// the outer result is the read's, and the inner one the check of [`Self::from_stored`].
    ///
    /// Returns the read's future with the check mapped onto its output, as
    /// [`Self::deserialize_with`] does.
    #[inline]
    pub(crate) fn read_with(
        repository: Arc<RepositoryContext>,
        hash: Hash,
        options: ReadOptions,
    ) -> impl Future<Output = Result<Result<Self, MetadataError>, immutable::ImmutableError>> {
        Self::read_stored(repository, hash, options).map(|read| read.map(Self::from_stored))
    }

    /// The read of the stored blob `hash` names, with `options`, refusing one larger than
    /// [`METADATA_MAX_SIZE`].
    #[inline]
    fn read_stored(
        repository: Arc<RepositoryContext>,
        hash: Hash,
        options: ReadOptions,
    ) -> impl Future<Output = Result<Bytes, immutable::ImmutableError>> {
        let address = Address {
            hash,
            context: Context::default(),
        };
        immutable::read(
            repository,
            address,
            None, /* No range, read all */
            options.with_max_content_size(METADATA_MAX_SIZE as u64),
        )
    }

    /// The metadata that the stored blob `buffer` holds, refusing a buffer whose entry chain
    /// [`Self::check_buffer`] doesn't accept.
    ///
    /// This is the only way bytes this process did not write become a [`Metadata`], so it is the
    /// one place the entry chain has to be checked: a buffer built by [`Self::set`] is correct by
    /// construction and pays nothing. The check is one pass of integer arithmetic over the entries,
    /// against a fetch that dominates it.
    fn from_stored(buffer: Bytes) -> Result<Self, MetadataError> {
        let metadata = Metadata::new_with_buffer(BytesMut::from(buffer));
        metadata.check_buffer()?;
        Ok(metadata)
    }

    pub async fn serialize(
        &self,
        repository: Arc<RepositoryContext>,
    ) -> Result<Hash, MetadataError> {
        self.serialize_with_tracker(repository, None).await
    }

    /// Tracker-aware variant of [`serialize`]: routes the metadata write
    /// through the supplied [`WriteTracker`] so a commit can await the
    /// background upload before finalising its branch pointer.
    pub async fn serialize_with_tracker(
        &self,
        repository: Arc<RepositoryContext>,
        tracker: Option<Arc<lore_storage::write_tracker::WriteTracker>>,
    ) -> Result<Hash, MetadataError> {
        if self.is_empty() {
            return Ok(Hash::default());
        }

        self.check_size()?;

        let buffer = self.buffer.clone();
        let address = immutable::write_with_tracker(
            repository.clone(),
            Context::default(),
            buffer.freeze(),
            immutable::write_options_from_repository(repository.clone())
                .with_local_cache_priority(),
            tracker,
        )
        .await
        .forward::<MetadataError>("writing metadata")?;

        Ok(address.hash)
    }

    /// Serialize metadata to the local immutable store only (never uploaded to remote).
    pub async fn serialize_local(
        &self,
        repository: Arc<RepositoryContext>,
    ) -> Result<Hash, MetadataError> {
        if self.is_empty() {
            return Ok(Hash::default());
        }

        self.check_size()?;

        let buffer = self.buffer.clone();
        let address = immutable::write(
            repository.clone(),
            Context::default(),
            buffer.freeze(),
            lore_storage::WriteOptions::default()
                .with_local_cache_priority()
                .no_remote_write(),
        )
        .await
        .forward::<MetadataError>("writing metadata (local)")?;

        Ok(address.hash)
    }

    /// Write the metadata through the immutable data pipeline, over the store and the storage
    /// session of `repository`, with `options`, and answer its hash: zero for empty metadata, which
    /// writes nothing, and before any write, [`Oversized`] over [`METADATA_MAX_SIZE`].
    ///
    /// The write reads the buffer in place where it fits one fragment, and copies it otherwise
    /// ([`immutable::write_borrowed`]), where [`Self::serialize`] copies it whole first.
    ///
    /// Returns the write's future mapped to the hash, without a future of its own.
    #[inline]
    pub fn serialize_borrowed(
        &self,
        repository: Arc<RepositoryContext>,
        options: lore_storage::WriteOptions,
    ) -> impl Future<Output = Result<Hash, MetadataError>> + '_ {
        if self.is_empty() {
            return Either::Left(std::future::ready(Ok(Hash::default())));
        }
        if let Err(err) = self.check_size() {
            return Either::Left(std::future::ready(Err(err)));
        }
        Either::Right(
            immutable::write_borrowed(repository, Context::default(), &self.buffer, options).map(
                |written| {
                    written
                        .map(|address| address.hash)
                        .forward::<MetadataError>("writing metadata")
                },
            ),
        )
    }

    /// Write the metadata at the remote as [`Self::serialize_borrowed`] does, and answer its hash:
    /// zero for empty metadata, which writes nothing; before any write, [`Oversized`] over
    /// [`METADATA_MAX_SIZE`], and [`NoRemote`] for a context without a remote.
    ///
    /// It asks to keep no payload, so the store it writes through records each fragment the upload
    /// makes durable without a payload it didn't already hold. That store still keeps the payload
    /// of a fragment list, and of a fragment whose upload failed. The hash is answered whatever
    /// the upload's outcome, since the pipeline doesn't say why an upload failed: the caller learns
    /// at the remote whether the blob arrived. Unlike [`Self::serialize`], it uploads in a dry run
    /// too.
    ///
    /// Returns the write's future, without a future of its own.
    #[inline]
    pub fn serialize_remote(
        &self,
        repository: Arc<RepositoryContext>,
    ) -> impl Future<Output = Result<Hash, MetadataError>> + '_ {
        if repository.is_offline() && !self.is_empty() {
            let refused = self
                .check_size()
                .and_then(|()| Err::<Hash, _>(MetadataError::from(NoRemote)));
            return Either::Left(std::future::ready(refused));
        }
        Either::Right(self.serialize_borrowed(
            repository,
            lore_storage::WriteOptions::default().with_remote_write(),
        ))
    }

    /// Refuse metadata larger than [`METADATA_MAX_SIZE`] with [`Oversized`].
    pub fn check_size(&self) -> Result<(), MetadataError> {
        if self.buffer.len() > METADATA_MAX_SIZE {
            return Err(MetadataError::from(Oversized {
                context: format!(
                    "metadata size {} exceeds {METADATA_MAX_SIZE} byte limit; store \
                     large values as separate blobs and reference them via hash",
                    self.buffer.len()
                ),
            }));
        }
        Ok(())
    }

    pub fn set_branch(&mut self, branch: BranchId) -> Result<(), MetadataError> {
        self.set_context(BRANCH, branch)
    }

    pub fn get_branch(&self) -> Result<BranchId, MetadataError> {
        self.get_context(BRANCH)
    }

    pub fn set_timestamp(&mut self, timestamp: u64) -> Result<(), MetadataError> {
        self.set_u64(TIMESTAMP, timestamp)
    }

    pub fn get_timestamp(&self) -> Result<u64, MetadataError> {
        self.get_u64(TIMESTAMP)
    }

    pub fn get_string<'a>(&'a self, key: &str) -> Result<&'a str, MetadataError> {
        Self::to_string(self.get(key.as_bytes())?)
    }

    pub fn get_context(&self, key: &str) -> Result<Context, MetadataError> {
        Self::to_context(self.get(key.as_bytes())?)
    }

    pub fn get_hash(&self, key: &str) -> Result<Hash, MetadataError> {
        Self::to_hash(self.get(key.as_bytes())?)
    }

    pub fn get_address(&self, key: &str) -> Result<Address, MetadataError> {
        Self::to_address(self.get(key.as_bytes())?)
    }

    pub fn get_u64(&self, key: &str) -> Result<u64, MetadataError> {
        Self::to_u64(self.get(key.as_bytes())?)
    }

    pub fn get_bool(&self, key: &str) -> Result<bool, MetadataError> {
        Self::to_bool(self.get(key.as_bytes())?)
    }

    pub fn get_binary(&self, key: &str) -> Result<&[u8], MetadataError> {
        self.get(key.as_bytes())
    }

    /// Returns the raw value bytes and the [`MetadataType`] for the given key.
    pub fn get_typed(&self, key: &str) -> Result<(&[u8], MetadataType), MetadataError> {
        self.find_typed(key)?.ok_or_else(|| {
            FileNotFound {
                resource: "metadata key".into(),
            }
            .into()
        })
    }

    /// The value and the type tag of the first entry under each of `keys`, in their order, a key
    /// named twice found in both its slots, `None` for a key the metadata doesn't hold, from one
    /// scan of its entries that stops once it has found them all. Costs, per entry it reads, a
    /// comparison with each of `keys` not found yet, and allocates nothing.
    pub fn first_entries<const N: usize>(&self, keys: &[&str; N]) -> [Option<(&[u8], u32)>; N] {
        let mut found = [None; N];
        let mut missing = N;
        for (entry, value, tag) in self.entries() {
            for (at, key) in keys.iter().enumerate() {
                if found[at].is_none() && key.as_bytes() == entry {
                    found[at] = Some((value, tag));
                    missing -= 1;
                }
            }
            if missing == 0 {
                break;
            }
        }
        found
    }

    /// [`Self::find_typed`] for each of `keys`, in their order, from one scan of the entries
    /// ([`Self::first_entries`]): a key's tag this build doesn't know fails that key alone.
    pub fn find_typed_each<const N: usize>(&self, keys: &[&str; N]) -> [TypedEntry<'_>; N] {
        self.first_entries(keys).map(|entry| {
            entry
                .map(|(value, tag)| Ok((value, MetadataType::try_from(tag)?)))
                .transpose()
        })
    }

    /// The raw value bytes and the [`MetadataType`] for the given key, `None` where the metadata
    /// doesn't hold the key.
    pub fn find_typed(&self, key: &str) -> Result<Option<(&[u8], MetadataType)>, MetadataError> {
        let key = key.as_bytes();
        let header_size = std::mem::size_of::<u32>() * 2;
        let item_size = std::mem::size_of::<u32>() * 3;

        let mut offset = header_size;
        let buffer = self.buffer.as_ref();
        while offset < self.buffer.len() {
            let raw_pointer = unsafe { buffer.as_ptr().add(offset).cast::<MetadataItem>() };
            let item: MetadataItem = unsafe { raw_pointer.read_unaligned() };

            let key_length = item.key_length as usize;
            let value_length = item.value_length as usize;
            let value_type = item.value_type;
            offset += item_size;

            let key_data = unsafe { buffer.as_ptr().add(offset) };
            let key_slice = unsafe { std::slice::from_raw_parts(key_data, key_length) };
            offset += key_length;

            if key_slice == key {
                let value_data = unsafe { buffer.as_ptr().add(offset) };
                let value_slice = unsafe { std::slice::from_raw_parts(value_data, value_length) };
                return Ok(Some((value_slice, MetadataType::try_from(value_type)?)));
            }

            offset += value_length;
        }
        Ok(None)
    }

    /// Whether the metadata holds `key`, whatever the type and the value it holds for it.
    pub fn holds_key(&self, key: &str) -> bool {
        !matches!(self.find_typed(key), Ok(None))
    }

    /// Whether the metadata holds `key` with a value of type `value_type` equal to `value`, the
    /// bytes a metadata buffer stores for a value of that type. Two Boolean values are equal where
    /// both are zero or both are not.
    pub fn holds_value(&self, key: &str, value: &[u8], value_type: MetadataType) -> bool {
        let is_set = |bytes: &[u8]| bytes.iter().any(|byte| *byte != 0);
        match self.find_typed(key) {
            Ok(Some((held, held_type))) if held_type == value_type => match value_type {
                MetadataType::Boolean => is_set(held) == is_set(value),
                _ => held == value,
            },
            _ => false,
        }
    }

    pub fn to_string(value: &[u8]) -> Result<&str, MetadataError> {
        Ok(std::str::from_utf8(value).internal("metadata type mismatch")?)
    }

    pub fn to_context(value: &[u8]) -> Result<Context, MetadataError> {
        if value.len() == std::mem::size_of::<Context>() {
            Ok(value.into())
        } else {
            Err(MetadataError::internal("metadata type mismatch"))
        }
    }

    pub fn to_hash(value: &[u8]) -> Result<Hash, MetadataError> {
        if value.len() == std::mem::size_of::<Hash>() {
            Ok(value.into())
        } else {
            Err(MetadataError::internal("metadata type mismatch"))
        }
    }

    pub fn to_address(value: &[u8]) -> Result<Address, MetadataError> {
        if value.len() == std::mem::size_of::<Address>() {
            Ok(value.into())
        } else {
            Err(MetadataError::internal("metadata type mismatch"))
        }
    }

    pub fn to_u64(value: &[u8]) -> Result<u64, MetadataError> {
        if value.len() == std::mem::size_of::<u64>() {
            // Spelled as an explicit `TryFrom` so the error type is resolved
            // here. Left to inference it stays an inference variable, and
            // `.internal()` then matches both `WrapInternal` and the
            // error-set guard, which is an ambiguity rather than a real
            // finding: the error is `TryFromSliceError`, a foreign type.
            Ok(u64::from_le_bytes(
                <[u8; 8]>::try_from(value).internal("metadata type mismatch")?,
            ))
        } else {
            Err(MetadataError::internal("metadata type mismatch"))
        }
    }

    /// Decode caller-supplied text into the stored byte form for `format`.
    ///
    /// For the verbs whose API takes text plus a separate format tag —
    /// `lore_revision_metadata_set` and its file, branch and repository
    /// siblings. The revision-tree verbs take a typed value instead and never
    /// reach this.
    ///
    /// Every type with a byte encoding of its own is parsed here, so a value
    /// stored under a tag really holds that type: reading it back through
    /// [`Self::get_typed`] and the matching `to_*` helper round-trips. Text that
    /// does not parse is refused rather than stored raw. `String` and `Binary`
    /// keep the text's own bytes, which is what those types mean — so a binary
    /// value set this way can only carry bytes that are valid text, which is one
    /// reason the revision-tree verbs take a typed value.
    pub fn decode_to_value(value: &str, format: &MetadataType) -> Result<Vec<u8>, MetadataError> {
        Ok(ParsedValue::parse(value, *format)?.bytes(value).to_vec())
    }

    pub fn to_bool(value: &[u8]) -> Result<bool, MetadataError> {
        if value.len() == 1 {
            Ok(value[0] != 0)
        } else {
            Err(MetadataError::internal("metadata type mismatch"))
        }
    }

    #[lore_macro::test_pub]
    fn get<'a>(&'a self, key: &[u8]) -> Result<&'a [u8], MetadataError> {
        if self.is_empty() {
            return Err(FileNotFound {
                resource: "metadata key".into(),
            }
            .into());
        }

        let header_size = std::mem::size_of::<u32>() * 2;
        let item_size = std::mem::size_of::<u32>() * 3;

        let mut offset = header_size;
        let buffer = self.buffer.as_ref();
        while offset < self.buffer.len() {
            let raw_pointer = unsafe { buffer.as_ptr().add(offset).cast::<MetadataItem>() };
            let item: MetadataItem = unsafe { raw_pointer.read_unaligned() };

            let key_length = item.key_length as usize;
            let value_length = item.value_length as usize;
            offset += item_size;

            let key_data = unsafe { buffer.as_ptr().add(offset) };
            let key_slice = unsafe { std::slice::from_raw_parts(key_data, key_length) };
            offset += key_length;

            if key_slice == key {
                let value_data = unsafe { buffer.as_ptr().add(offset) };
                return Ok(unsafe { std::slice::from_raw_parts(value_data, value_length) });
            }

            offset += value_length;
        }
        Err(FileNotFound {
            resource: "metadata key".into(),
        }
        .into())
    }

    pub fn set_string(&mut self, key: &str, value: &str) -> Result<(), MetadataError> {
        self.set(key.as_bytes(), value.as_bytes(), MetadataType::String)?;
        Ok(())
    }

    pub fn set_u64(&mut self, key: &str, value: u64) -> Result<(), MetadataError> {
        self.set(
            key.as_bytes(),
            value.to_le_bytes().as_slice(),
            MetadataType::Numeric,
        )?;
        Ok(())
    }

    pub fn set_context(&mut self, key: &str, value: Context) -> Result<(), MetadataError> {
        self.set(key.as_bytes(), value.as_bytes(), MetadataType::Context)?;
        Ok(())
    }

    pub fn set_hash(&mut self, key: &str, value: Hash) -> Result<(), MetadataError> {
        self.set(key.as_bytes(), value.as_bytes(), MetadataType::Hash)?;
        Ok(())
    }

    pub fn set_address(&mut self, key: &str, value: Address) -> Result<(), MetadataError> {
        self.set(key.as_bytes(), value.as_bytes(), MetadataType::Address)?;
        Ok(())
    }

    pub fn set_bool(&mut self, key: &str, value: bool) -> Result<(), MetadataError> {
        self.set(
            key.as_bytes(),
            if value { &[1u8] } else { &[0u8] },
            MetadataType::Boolean,
        )?;
        Ok(())
    }

    pub fn set_binary(&mut self, key: &str, value: &[u8]) -> Result<(), MetadataError> {
        self.set(key.as_bytes(), value, MetadataType::Binary)?;
        Ok(())
    }

    /// Stores already-encoded value bytes under `key` with an explicit
    /// [`MetadataType`], the write-side mirror of [`Self::get_typed`], and
    /// answers whether the buffer changed: `false` where `key` already holds
    /// `value` under `value_type`, which writes nothing.
    ///
    /// The typed setters above cover values Rust code holds as Rust types. A
    /// caller that arrives with encoded bytes and a separate type tag — anything
    /// crossing an FFI boundary — has no Rust type to dispatch on and needs this.
    pub fn set_typed(
        &mut self,
        key: &str,
        value: &[u8],
        value_type: MetadataType,
    ) -> Result<bool, MetadataError> {
        self.set(key.as_bytes(), value, value_type)
    }

    /// Remove a key from the metadata. Returns `true` if the key existed.
    pub fn remove_key(&mut self, key: &str) -> bool {
        self.remove(key.as_bytes())
    }

    /// Keep the entries `inherit` permits, drop the rest, and answer how many
    /// were dropped. Dropping none leaves the buffer byte-identical.
    ///
    /// Carrying nothing empties the buffer, which serializes to the zero hash a
    /// revision without metadata holds. A key that is not valid UTF-8 cannot be
    /// named in an inherit list, so it is never permitted.
    pub fn retain_inherited(&mut self, inherit: &MetadataInherit) -> usize {
        let dropped = self
            .retain_entries(|key| std::str::from_utf8(key).is_ok_and(|key| inherit.permits(key)));
        if self.buffer.len() == Self::HEADER_SIZE {
            self.buffer.clear();
        }
        dropped
    }

    /// Move the entries in `[from, to)` down to `write`, answering the cursor
    /// past them.
    fn shift_down(&mut self, from: usize, to: usize, write: usize) -> usize {
        if from == to {
            return write;
        }
        if write != from {
            self.buffer.copy_within(from..to, write);
        }
        write + (to - from)
    }

    /// Compact the entry chain down to the entries `keep` accepts, answering how
    /// many were dropped.
    ///
    /// Consecutive retained entries move as one block, so a single removal costs
    /// one copy and keeping or dropping everything costs none. An entry whose
    /// lengths reach past the buffer ends the walk, as in [`Self::walk`].
    #[lore_macro::test_pub]
    fn retain_entries(&mut self, mut keep: impl FnMut(&[u8]) -> bool) -> usize {
        if self.is_empty() {
            return 0;
        }

        let mut dropped = 0;
        let mut read = Self::HEADER_SIZE;
        let mut write = Self::HEADER_SIZE;
        let mut retained = Self::HEADER_SIZE;
        while read + Self::ITEM_SIZE <= self.buffer.len() {
            // SAFETY: the entry header fits, as just checked.
            let item: MetadataItem = unsafe {
                self.buffer
                    .as_ptr()
                    .add(read)
                    .cast::<MetadataItem>()
                    .read_unaligned()
            };
            let key_length = item.key_length as usize;
            let block = Self::ITEM_SIZE + key_length + item.value_length as usize;
            if read + block > self.buffer.len() {
                break;
            }

            let key_at = read + Self::ITEM_SIZE;
            if keep(&self.buffer[key_at..key_at + key_length]) {
                read += block;
            } else {
                write = self.shift_down(retained, read, write);
                read += block;
                retained = read;
                dropped += 1;
            }
        }

        write = self.shift_down(retained, read, write);
        self.buffer.truncate(write);
        dropped
    }

    fn remove(&mut self, key: &[u8]) -> bool {
        self.retain_entries(|stored| stored != key) > 0
    }

    /// How large a buffer holding this pair and nothing else would be: the
    /// buffer's own header, the pair's entry header, and the bytes.
    #[lore_macro::test_pub]
    fn stored_size(key_length: usize, value_length: usize) -> usize {
        Self::HEADER_SIZE + Self::ITEM_SIZE + key_length + value_length
    }

    /// Whether metadata could ever hold these pairs together, given
    /// [`METADATA_MAX_SIZE`]. The pairs' keys are taken to be distinct.
    ///
    /// Answers about the pairs alone, not about what a buffer already carries:
    /// pairs this refuses cannot be stored together however much else is
    /// removed, while pairs it accepts may still push a particular buffer past
    /// the limit. That total is checked by [`Self::check_size`], which every
    /// serialize calls.
    pub fn can_hold<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> bool {
        let entries = pairs.into_iter().fold(0usize, |size, (key, value)| {
            size.saturating_add(Self::ITEM_SIZE + key.len() + value.len())
        });
        Self::HEADER_SIZE.saturating_add(entries) <= METADATA_MAX_SIZE
    }

    /// Store `value` under `key` with `value_type`, answering whether the
    /// buffer changed.
    #[lore_macro::test_pub]
    fn set(
        &mut self,
        key: &[u8],
        value: &[u8],
        value_type: MetadataType,
    ) -> Result<bool, MetadataError> {
        let header_size = std::mem::size_of::<u32>() * 2;
        let item_size = std::mem::size_of::<u32>() * 3;

        let entry_size = Self::stored_size(key.len(), value.len());
        if entry_size > METADATA_MAX_SIZE {
            return Err(MetadataError::from(Oversized {
                context: format!(
                    "metadata entry needing {entry_size} bytes exceeds the whole \
                     {METADATA_MAX_SIZE} byte metadata limit; store large values as \
                     separate blobs and reference them via hash"
                ),
            }));
        }

        self.set_header()?;

        let mut offset = header_size;
        while offset < self.buffer.len() {
            let buffer = self.buffer.as_mut();
            let raw_pointer = unsafe { buffer.as_ptr().add(offset).cast::<MetadataItem>() };
            let item: MetadataItem = unsafe { raw_pointer.read_unaligned() };

            let key_length = item.key_length as usize;
            let value_length = item.value_length as usize;
            let start_offset = offset;
            offset += item_size;

            let key_data = unsafe { buffer.as_ptr().add(offset) };
            let key_slice = unsafe { std::slice::from_raw_parts(key_data, key_length) };
            offset += key_length;

            if key == key_slice {
                if value_length == value.len() {
                    let tag = value_type as u32;
                    if item.value_type == tag && buffer[offset..offset + value_length] == *value {
                        return Ok(false);
                    }
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            std::ptr::addr_of!(tag).cast::<u8>(),
                            buffer
                                .as_mut_ptr()
                                .add(start_offset + std::mem::size_of::<u32>() * 2),
                            std::mem::size_of::<u32>(),
                        );
                        std::ptr::copy_nonoverlapping(
                            value.as_ptr(),
                            buffer.as_mut_ptr().add(offset),
                            value.len(),
                        );
                    }
                    return Ok(true);
                }

                // Erase the current key-value pair by moving remaining items
                let block_size = item_size + key_length + value_length;
                let next_offset = start_offset + block_size;
                if buffer.len() > next_offset {
                    unsafe {
                        std::ptr::copy(
                            buffer.as_mut_ptr().add(next_offset),
                            buffer.as_mut_ptr().add(start_offset),
                            self.buffer.len() - next_offset,
                        );
                    }
                    self.buffer.truncate(self.buffer.len() - block_size);
                } else {
                    self.buffer.truncate(start_offset);
                }

                break;
            }

            offset += value_length;
        }

        let block_size = item_size + key.len() + value.len();
        let current_size = self.buffer.len();
        let next_size = current_size + block_size;
        if next_size > self.buffer.capacity() {
            // reserve takes "additional bytes to insert", so always pass
            // the block size (or a minimum 4KiB slab) regardless of the
            // current slack between len and capacity.
            self.buffer.reserve(std::cmp::max(block_size, 4000));
        }

        let item = MetadataItem {
            key_length: key.len() as u32,
            value_length: value.len() as u32,
            value_type: value_type as u32,
        };
        let item_pointer = unsafe {
            self.buffer
                .as_mut_ptr()
                .add(current_size)
                .cast::<MetadataItem>()
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                std::ptr::addr_of!(item).cast::<u8>(),
                item_pointer.cast::<u8>(),
                item_size,
            );
        }
        offset = current_size + item_size;

        unsafe {
            std::ptr::copy_nonoverlapping(
                key.as_ptr(),
                self.buffer.as_mut_ptr().add(offset),
                key.len(),
            );
        }
        offset += key.len();

        unsafe {
            std::ptr::copy_nonoverlapping(
                value.as_ptr(),
                self.buffer.as_mut_ptr().add(offset),
                value.len(),
            );
        }

        unsafe { self.buffer.set_len(next_size) };

        Ok(true)
    }

    fn set_header(&mut self) -> Result<(), MetadataError> {
        if self.is_empty() {
            self.buffer.reserve(4000);

            let header_size = std::mem::size_of::<u32>() * 2;
            let header = MetadataHeader {
                magic: MAGIC,
                version: VERSION,
            };
            let header_pointer = self.buffer.as_mut_ptr().cast::<MetadataHeader>();

            unsafe {
                std::ptr::copy_nonoverlapping(
                    std::ptr::addr_of!(header).cast::<u8>(),
                    header_pointer.cast::<u8>(),
                    header_size,
                );
            }

            unsafe { self.buffer.set_len(header_size) };
        }

        Ok(())
    }

    /// Establish that the buffer is a metadata blob this build can read, and
    /// that its entry chain stays inside it, failing one that isn't as
    /// [`Damaged`]. A blob of a version this build doesn't read fails as not
    /// supported.
    ///
    /// Every accessor walks the chain with raw pointers and takes the stored
    /// lengths at their word, which is only sound because a buffer that reached
    /// one has been through here. Bytes arriving from the store are checked once
    /// on the way in rather than on every lookup, so a blob that was truncated
    /// or written by something that disagrees with this layout is refused
    /// instead of read past.
    #[lore_macro::test_pub]
    fn check_buffer(&self) -> Result<(), MetadataError> {
        let buffer_size = self.buffer.len();
        if buffer_size == 0 {
            return Ok(());
        }

        let header_size = std::mem::size_of::<u32>() * 2;
        let item_size = std::mem::size_of::<u32>() * 3;
        if header_size > buffer_size {
            return Err(Damaged::internal("bad metadata header"));
        }

        let buffer = self.buffer.as_ref();
        let raw_pointer = buffer.as_ptr().cast::<MetadataHeader>();
        let header: MetadataHeader = unsafe { raw_pointer.read_unaligned() };
        if header.magic != MAGIC {
            return Err(Damaged::internal("bad metadata header"));
        }
        if header.version != VERSION {
            // Handle version change when modifying VERSION.
            return Err(NotSupported {
                operation: format!("reading metadata of version {}", header.version),
            }
            .into());
        }

        // Each bound is checked against the room left before it is consumed, so
        // `offset` only ever lands on or before the end and the subtractions
        // cannot wrap.
        let mut offset = header_size;
        while offset < buffer_size {
            if item_size > buffer_size - offset {
                return Err(Damaged::internal("truncated metadata entry"));
            }
            // SAFETY: the entry header fits, as just checked.
            let item: MetadataItem = unsafe {
                buffer
                    .as_ptr()
                    .add(offset)
                    .cast::<MetadataItem>()
                    .read_unaligned()
            };
            offset += item_size;

            let payload = item.key_length as usize + item.value_length as usize;
            if payload > buffer_size - offset {
                return Err(Damaged::internal("metadata entry overruns the buffer"));
            }
            offset += payload;
        }

        Ok(())
    }

    /// Refuse metadata that holds a key more than once with [`InvalidArguments`], whatever the
    /// entries' type tags, and metadata over [`METADATA_MAX_SIZE`] with [`Oversized`].
    ///
    /// Takes each entry's key with its hash ([`lore_storage::hash_string_bytes`]) in one walk of
    /// the entries, into one allocation sized to the most entries the buffer can hold, sorts them
    /// by hash, comparing the keys' bytes only where two hashes are equal, and compares
    /// neighbours. A key held twice has equal hashes, so its entries are neighbours.
    /// [`METADATA_MAX_SIZE`] bounds the entry count: an entry takes [`Self::ITEM_SIZE`] bytes and
    /// its key, so metadata holds at most 87,380 entries, and at most 74,307 of distinct keys,
    /// since only 257 keys are shorter than two bytes and 65,536 are two bytes long.
    pub fn check_unique_keys(&self) -> Result<(), MetadataError> {
        self.check_size()?;
        let buffer = self.buffer.as_ref();
        let mut keys = Vec::with_capacity(buffer.len() / Self::ITEM_SIZE);
        keys.extend(self.entries().map(|(key, _, _)| {
            (
                lore_storage::hash_string_bytes(key),
                Self::key_span(buffer, key),
            )
        }));
        let key_of = |&(start, end): &(u32, u32)| &buffer[start as usize..end as usize];
        keys.sort_unstable_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| key_of(&left.1).cmp(key_of(&right.1)))
        });
        match keys
            .windows(2)
            .find(|pair| pair[0].0 == pair[1].0 && key_of(&pair[0].1) == key_of(&pair[1].1))
        {
            Some(pair) => Err(Self::doubled_key(key_of(&pair[0].1))),
            None => Ok(()),
        }
    }

    /// Where `key`, a slice of `buffer`, starts and ends in it. Both fit in a `u32` for a buffer of
    /// at most [`METADATA_MAX_SIZE`] bytes.
    fn key_span(buffer: &[u8], key: &[u8]) -> (u32, u32) {
        let start = key.as_ptr() as usize - buffer.as_ptr() as usize;
        (start as u32, (start + key.len()) as u32)
    }

    /// The refusal of a buffer that holds `key` more than once, naming at most the first
    /// [`Self::KEY_SHOWN`] bytes of the key, so that a key of up to [`METADATA_MAX_SIZE`] bytes
    /// doesn't size the message.
    fn doubled_key(key: &[u8]) -> MetadataError {
        let shown = &key[..key.len().min(Self::KEY_SHOWN)];
        let cut = if shown.len() < key.len() { "..." } else { "" };
        InvalidArguments {
            reason: format!(
                "metadata holds the key `{}{cut}` more than once",
                String::from_utf8_lossy(shown)
            ),
        }
        .into()
    }

    /// Visit every entry this build can read, in stored order.
    ///
    /// An entry stored under a kind this build does not know is passed over
    /// rather than ending the walk: the keys either side of it are still
    /// readable, and a kind that cannot be named here is not one a caller could
    /// have acted on. A caller that must know a specific key was unreadable
    /// asks for it by name through [`Self::get_typed`], which refuses it, and
    /// one that must count such entries reads them with [`Self::entries`].
    pub fn walk<F>(&self, mut work: F)
    where
        F: FnMut(&[u8], &[u8], MetadataType),
    {
        for (key, value, tag) in self.entries() {
            if let Ok(value_type) = MetadataType::try_from(tag) {
                work(key, value, value_type);
            }
        }
    }

    /// Every entry in stored order as its key, its value and the type tag it is stored under,
    /// whether or not [`MetadataType`] defines it.
    ///
    /// Cannot fail: a buffer read from the store was checked on the way in and
    /// one built here is written entry by entry, so there is nothing left for
    /// the walk itself to reject. An entry whose lengths reach past the buffer ends it.
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], &[u8], u32)> {
        let buffer = self.buffer.as_ref();
        let mut offset = Self::HEADER_SIZE;
        std::iter::from_fn(move || {
            if offset + Self::ITEM_SIZE > buffer.len() {
                return None;
            }
            // SAFETY: the entry header fits, as just checked.
            let item: MetadataItem = unsafe {
                buffer
                    .as_ptr()
                    .add(offset)
                    .cast::<MetadataItem>()
                    .read_unaligned()
            };
            let key_at = offset + Self::ITEM_SIZE;
            let value_at = key_at + item.key_length as usize;
            let end = value_at + item.value_length as usize;
            if end > buffer.len() {
                return None;
            }
            offset = end;
            Some((
                &buffer[key_at..value_at],
                &buffer[value_at..end],
                item.value_type,
            ))
        })
    }

    /// The addresses the address values name, in stored order. An address with a zero hash names
    /// empty content, which is stored as no blob, so it is left out.
    pub fn address_values(&self) -> Vec<Address> {
        let mut addresses = Vec::new();
        self.walk(|_key: &[u8], value: &[u8], value_type: MetadataType| {
            if value_type == MetadataType::Address && value.len() == std::mem::size_of::<Address>()
            {
                let address: Address = value.into();
                if !address.hash.is_zero() {
                    addresses.push(address);
                }
            }
        });
        addresses
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

unsafe impl Send for Metadata {}

#[cfg(feature = "test-util")]
pub mod test_util {
    use super::Metadata;

    impl Metadata {
        /// Append an entry of `key` and `value` under the type tag `tag` after the entries of
        /// this metadata, which must hold one so that its header is written. No setter writes a
        /// tag [`super::MetadataType`] doesn't define, or a second entry of a key.
        pub fn append_raw_entry(&mut self, key: &[u8], value: &[u8], tag: u32) {
            for field in [key.len() as u32, value.len() as u32, tag] {
                self.buffer.extend_from_slice(&field.to_ne_bytes());
            }
            self.buffer.extend_from_slice(key);
            self.buffer.extend_from_slice(value);
        }
    }
}
