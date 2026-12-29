// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! How a repository enforces each axis of its lock policy, held in the repository metadata keys
//! [`LOCK_ENFORCEMENT`](crate::metadata::repository::LOCK_ENFORCEMENT) and
//! [`CHAIN_ENFORCEMENT`](crate::metadata::repository::CHAIN_ENFORCEMENT).

use lore_base::error::InvalidArguments;
use serde::Serialize;

use crate::metadata::Metadata;
use crate::metadata::MetadataError;
use crate::metadata::MetadataType;
use crate::metadata::TypedEntry;

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// How a repository enforces one axis of its lock policy.
#[derive(
    Debug,
    Copy,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreEnforcement {
    /// What the axis doesn't approve is refused. A repository that sets no value is strict.
    #[default]
    Strict = 0,
    /// What the axis doesn't approve proceeds, with a warning.
    Advisory = 1,
}

impl LoreEnforcement {
    /// The value of a key that holds this enforcement.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Advisory => "advisory",
        }
    }

    /// The enforcement `metadata` holds under `key`: [`Self::Strict`] where the key is absent,
    /// and an error where it holds anything but the text `strict` or `advisory`:
    /// [`InvalidArguments`] for another value or another known type. Allocates only for the error.
    pub fn from_metadata(metadata: &Metadata, key: &str) -> Result<Self, MetadataError> {
        Self::from_entry(key, metadata.find_typed(key))
    }

    /// The enforcement `entry`, the key `key`'s value and type as [`Metadata::find_typed`] reads
    /// it, gives: as [`Self::from_metadata`] reads it.
    pub fn from_entry(key: &str, entry: TypedEntry<'_>) -> Result<Self, MetadataError> {
        match entry? {
            Some((value, kind)) => Self::from_value(key, value, kind),
            None => Ok(Self::Strict),
        }
    }

    /// The enforcement `value`, of type `kind`, gives the key `key`: an error where it is anything
    /// but the text `strict` or `advisory`, [`InvalidArguments`] naming `key`. Allocates only for
    /// the error.
    pub fn from_value(key: &str, value: &[u8], kind: MetadataType) -> Result<Self, MetadataError> {
        match (kind, value) {
            (MetadataType::String, b"strict") => Ok(Self::Strict),
            (MetadataType::String, b"advisory") => Ok(Self::Advisory),
            _ => Err(MetadataError::from(InvalidArguments {
                reason: format!(
                    "the repository metadata key `{key}` holds neither `strict` nor `advisory`"
                ),
            })),
        }
    }

    /// The enforcement `entry` gives, as [`Self::from_entry`] reads it, where a value it refuses
    /// reads as [`Self::Strict`] once `refused` has taken the error. Allocates only for a refused
    /// value.
    pub fn from_entry_or_strict(
        key: &str,
        entry: TypedEntry<'_>,
        refused: impl FnOnce(MetadataError),
    ) -> Self {
        Self::from_entry(key, entry).unwrap_or_else(|error| {
            refused(error);
            Self::Strict
        })
    }
}
