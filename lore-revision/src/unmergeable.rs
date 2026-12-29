// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Whether a file is unmergeable. A file's own decision, held in its node's mode
//! ([`NodeFileMode::unmergeable`]), decides where the node carries one; otherwise the repository's
//! extension list does, held in the repository metadata key
//! [`UNMERGEABLE`](crate::metadata::repository::UNMERGEABLE).

use std::sync::Arc;

use lore_base::error::InvalidArguments;

use crate::metadata::Metadata;
use crate::metadata::MetadataError;
use crate::metadata::MetadataType;
use crate::metadata::TypedEntry;
use crate::metadata::repository::UNMERGEABLE;
use crate::node::Node;
use crate::node::NodeFileMode;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::state::State;
use crate::state::StateError;

/// The extensions a repository declares unmergeable, parsed once from the value of its
/// [`UNMERGEABLE`] key so that matching a name allocates nothing.
///
/// The value is a comma-separated list. Each entry is trimmed of surrounding whitespace and of
/// one leading `.`, so `psd`, ` psd ` and `.psd` name the same extension, and an entry left
/// empty is ignored. Entries compare case-insensitively, folded to lowercase character by
/// character, and may hold a dot of their own, as `tar.gz` does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnmergeableExtensions {
    /// The entries folded to lowercase, sorted and without duplicates.
    extensions: Box<[Box<str>]>,
}

/// How a file's unmergeability was decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmergeableSource {
    /// The file's own decision, held in its mode, which decides whatever the extension list says.
    File,
    /// An entry of the repository's extension list, matched by the file's name.
    ExtensionList,
    /// Neither: the node is no file, or the file carries no decision of its own and no entry of
    /// the list matches it, so it is mergeable.
    Neither,
}

/// A file's unmergeability, and what decided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unmergeability {
    /// Whether the file is unmergeable.
    pub unmergeable: bool,
    /// What decided it.
    pub source: UnmergeableSource,
}

impl Unmergeability {
    /// Mergeable, with nothing deciding it.
    const UNDECIDED: Unmergeability = Unmergeability {
        unmergeable: false,
        source: UnmergeableSource::Neither,
    };
}

/// `text` folded to lowercase one character at a time, the fold both sides of a match use.
#[inline]
fn fold(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(char::to_lowercase)
}

impl UnmergeableExtensions {
    /// Parses a value of the [`UNMERGEABLE`] key, as the type describes.
    pub fn parse(list: &str) -> Self {
        let mut extensions: Vec<Box<str>> = list
            .split(',')
            .map(|entry| {
                let entry = entry.trim();
                entry.strip_prefix('.').unwrap_or(entry)
            })
            .filter(|entry| !entry.is_empty())
            .map(|entry| fold(entry).collect::<String>().into_boxed_str())
            .collect();
        extensions.sort_unstable();
        extensions.dedup();
        UnmergeableExtensions {
            extensions: extensions.into_boxed_slice(),
        }
    }

    /// The list `metadata` holds under [`UNMERGEABLE`]: empty where the key is absent, and
    /// [`InvalidArguments`] where it holds a value other than UTF-8 text.
    pub fn from_metadata(metadata: &Metadata) -> Result<Self, MetadataError> {
        Self::from_entry(metadata.find_typed(UNMERGEABLE))
    }

    /// The list `entry`, the value and type of [`UNMERGEABLE`] as [`Metadata::find_typed`] reads
    /// it, gives: as [`Self::from_metadata`] reads it.
    pub fn from_entry(entry: TypedEntry<'_>) -> Result<Self, MetadataError> {
        let Some((value, kind)) = entry? else {
            return Ok(Self::default());
        };
        match (kind, std::str::from_utf8(value)) {
            (MetadataType::String, Ok(list)) => Ok(Self::parse(list)),
            _ => Err(MetadataError::from(InvalidArguments {
                reason: format!("the repository metadata key `{UNMERGEABLE}` holds no text"),
            })),
        }
    }

    /// Whether the list holds no extension, so that no file is unmergeable by it.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// Whether the node name `name` has an extension the list holds.
    ///
    /// A name's extensions are what follows each `.` in it but at its start: `archive.tar.gz`
    /// has `tar.gz` and `gz`, while `.gitignore` and `README` have none. Each takes one binary
    /// search of the list, comparing without allocating.
    pub fn matches(&self, name: &str) -> bool {
        name.match_indices('.')
            .filter(|&(index, _)| index > 0)
            .any(|(index, _)| self.contains(&name[index + 1..]))
    }

    /// Whether the list holds `extension`, compared as folded.
    #[inline]
    fn contains(&self, extension: &str) -> bool {
        self.extensions
            .binary_search_by(|entry| entry.chars().cmp(fold(extension)))
            .is_ok()
    }
}

/// Whether the node `node_id`, whose record is `node`, is unmergeable, and what decided it.
///
/// Only a file can be unmergeable: any other node answers mergeable, decided by neither source.
/// A file whose mode carries a decision answers it from the record alone. A file left to the
/// extension list answers mergeable from the record alone where the list is empty, and otherwise
/// reads its own name once ([`State::node_name_ref`]), so the cost grows with neither the depth
/// of the tree nor its size.
pub async fn decide(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node_id: NodeID,
    node: &Node,
    extensions: &UnmergeableExtensions,
) -> Result<Unmergeability, StateError> {
    if let Some(decided) = decided_by_record(node, extensions) {
        return Ok(decided);
    }
    let name = state.node_name_ref(repository.clone(), node_id).await?;
    Ok(decided_by_name(&name, extensions))
}

/// [`decide`] for the node whose record is `node` and whose name is `name`, for a caller that has
/// read the name already.
pub fn decide_named(node: &Node, name: &str, extensions: &UnmergeableExtensions) -> Unmergeability {
    decided_by_record(node, extensions).unwrap_or_else(|| decided_by_name(name, extensions))
}

/// What [`decide`] answers for the node whose record is `node` without its name, `None` where the
/// name decides.
fn decided_by_record(node: &Node, extensions: &UnmergeableExtensions) -> Option<Unmergeability> {
    if !node.is_file() {
        return Some(Unmergeability::UNDECIDED);
    }
    if let Some(unmergeable) = NodeFileMode::unmergeable(node.mode) {
        return Some(Unmergeability {
            unmergeable,
            source: UnmergeableSource::File,
        });
    }
    extensions.is_empty().then_some(Unmergeability::UNDECIDED)
}

/// What [`decide`] answers for a file left to the extension list whose name is `name`.
fn decided_by_name(name: &str, extensions: &UnmergeableExtensions) -> Unmergeability {
    if extensions.matches(name) {
        Unmergeability {
            unmergeable: true,
            source: UnmergeableSource::ExtensionList,
        }
    } else {
        Unmergeability::UNDECIDED
    }
}
