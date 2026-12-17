// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_graph_revision_find_key` and `lore_revision_graph_revision_find_value`: find the
//! newest revision on a line whose metadata holds a key, or holds it with a value.
//!
//! A find walks one location: the local store under the `local` or `offline` flag and on a storage
//! handle without a remote, and otherwise the remote. The walk starts at the revision an
//! identifier names at that location and goes back through first parents. The location reports
//! one revision record for the revision it finds, then its location complete event.
//!
//! At the remote, the walk reads through the local store and stores there the states and metadata
//! it fetches ([`find::revision_by_metadata_paged_from`]). In the local store, a state or metadata
//! the store lacks ends the walk without a revision.

use std::sync::Arc;

use lore_base::error::RevisionNotFound;
use lore_base::types::Partition;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::find;
use lore_revision::find::MetadataTest;
use lore_revision::find::MetadataWalk;
use lore_revision::interface::LoreBranchLocation;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreString;
use lore_revision::protocol::RemoteEndpoint;

use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_graph::LoreRevisionIdentifier;
use crate::revision_graph::RevisionForm;
use crate::revision_graph::RevisionGraphError;
use crate::revision_graph::call::revision_graph_call;
use crate::revision_graph::locations::LocationAnswer;
use crate::revision_graph::locations::Locations;
use crate::revision_graph::locations::local_read_context;
use crate::revision_graph::locations::locations;
use crate::revision_graph::locations::remote_cached_context;
use crate::revision_graph::locations::revision_service;
use crate::revision_graph::record::emit_location_complete;
use crate::revision_graph::record::emit_revision;
use crate::revision_graph::revision_resolve::Resolved;
use crate::revision_graph::revision_resolve::resolve_at;
use crate::revision_graph::revision_resolve::resolve_cached_start;
use crate::storage::handle::LoreStore;
use crate::storage::store::PerCallFlags;
use crate::storage::store::StoreInternal;

/// Arguments for `lore_revision_graph_revision_find_key`.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(revision_find_key_impl)]
pub struct LoreRevisionGraphRevisionFindKeyArgs {
    /// Caller-chosen id echoed back in every event this surface defines for the call. Separate
    /// from `globals.correlation_id`.
    pub id: u64,
    /// Open storage handle the call reaches the repository through
    pub store: LoreStore,
    /// Repository the revision is found in
    pub repository: Partition,
    /// The revision the walk starts at
    pub from: LoreRevisionIdentifier,
    /// Metadata key a revision must hold. Not empty.
    pub key: LoreString,
    /// Most revisions the walk reads, the one it starts at included; 0 reads the whole line
    pub depth: u32,
}

/// Arguments for `lore_revision_graph_revision_find_value`.
#[repr(C)]
#[derive(
    Clone, Debug, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revision_find_value_impl)]
pub struct LoreRevisionGraphRevisionFindValueArgs {
    /// Caller-chosen id echoed back in every event this surface defines for the call. Separate
    /// from `globals.correlation_id`.
    pub id: u64,
    /// Open storage handle the call reaches the repository through
    pub store: LoreStore,
    /// Repository the revision is found in
    pub repository: Partition,
    /// The revision the walk starts at
    pub from: LoreRevisionIdentifier,
    /// Metadata key a revision must hold. Not empty.
    pub key: LoreString,
    /// Value a revision must hold for `key`, with the type its tag names, which must be a
    /// `LORE_METADATA_TYPE_*` tag
    pub value: LoreMetadata,
    /// Most revisions the walk reads, the one it starts at included; 0 reads the whole line
    pub depth: u32,
}

/// What every find takes: the call's id, the repository, where the walk starts and how far it
/// goes.
#[derive(Clone, Copy)]
struct Walk {
    id: u64,
    repository: Partition,
    from: LoreRevisionIdentifier,
    depth: u32,
}

impl Walk {
    /// The walk of the call `id` in `repository`, from the revision `from` names, at most `depth`
    /// revisions deep.
    fn new(id: u64, repository: Partition, from: LoreRevisionIdentifier, depth: u32) -> Self {
        Self {
            id,
            repository,
            from,
            depth,
        }
    }
}

/// Find the newest revision on a line whose metadata holds a key.
pub fn revision_find_key(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionFindKeyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revision_find_key_impl)
}

fn revision_find_key_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionFindKeyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    let per_call = PerCallFlags::from_globals(&globals);
    revision_graph_call(
        globals,
        callback,
        args.store,
        args,
        revision_find_key,
        async move |store, args| {
            let walk = Walk::new(args.id, args.repository, args.from, args.depth);
            let key = args.key.as_str();
            find_on_line(&store, per_call, walk, key, &|metadata| {
                metadata.holds_key(key)
            })
            .await
        },
    )
}

/// Find the newest revision on a line whose metadata holds a key with a value.
pub fn revision_find_value(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionFindValueArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revision_find_value_impl)
}

fn revision_find_value_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionFindValueArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    let per_call = PerCallFlags::from_globals(&globals);
    revision_graph_call(
        globals,
        callback,
        args.store,
        args,
        revision_find_value,
        async move |store, args| {
            let walk = Walk::new(args.id, args.repository, args.from, args.depth);
            let key = args.key.as_str();
            let (value, value_type) = args.value.to_stored();
            find_on_line(&store, per_call, walk, key, &|metadata| {
                metadata.holds_value(key, &value, value_type)
            })
            .await
        },
    )
}

/// Walks the line `walk` names at the one location the call consults, and reports the newest
/// revision whose metadata passes `test`, a test of each revision's metadata for `key`: the
/// location's revision record, where it finds one, then its location complete event.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// `InvalidArguments` for an empty `key`, a malformed identifier and contradicting location
/// flags, `NoRemote` where the call asks for the remote and the handle has none, the error of the
/// identifier's miss where the location doesn't hold the revision the walk starts at,
/// `RevisionNotFound` where no revision the walk read passes `test`, and a failure of the
/// location's work.
#[allow(clippy::manual_async_fn)]
fn find_on_line<'a>(
    store: &'a StoreInternal,
    per_call: PerCallFlags,
    walk: Walk,
    key: &'a str,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<(), RevisionGraphError>> + 'a {
    async move {
        if key.is_empty() {
            return Err(RevisionGraphError::invalid("the metadata key is empty"));
        }
        let form = walk.from.form()?;
        let (location, answer) = match locations(store, per_call)? {
            Locations::Local => (
                LoreBranchLocation::Local,
                find_local(store, walk, form, test).await,
            ),
            Locations::Remote(remote) | Locations::Both(remote) => (
                LoreBranchLocation::Remote,
                find_remote(store, &remote, walk, form, test).await,
            ),
        };
        let records = match &answer {
            Ok(Ok(Some(found))) => {
                emit_revision(walk.id, location, found.hash, found.number, found.branch)
            }
            _ => 0,
        };
        emit_location_complete(walk.id, location, records, &answer);
        match answer? {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(RevisionGraphError::from(RevisionNotFound {
                revision: format!("holding the metadata key `{key}`"),
            })),
            Err(miss) => Err(miss.error(form)),
        }
    }
}

/// Walks the line from the revision `form` names in the local store, as
/// [`find::revision_by_metadata_local`] walks it. `None` where no revision the walk read passes
/// `test`, and where the walk reaches a state or metadata the store lacks first.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn find_local<'a>(
    store: &'a StoreInternal,
    walk: Walk,
    form: RevisionForm,
    test: MetadataTest<'a>,
) -> impl Future<Output = LocationAnswer<Option<Resolved>>> + 'a {
    async move {
        let ctx = local_read_context(store, walk.repository);
        let start = match resolve_at(&ctx, form).await? {
            Ok(start) => start.hash,
            Err(miss) => return Ok(Err(miss)),
        };
        let found = find::revision_by_metadata_local(&ctx, start, walk.depth, test)
            .await
            .forward::<RevisionGraphError>("walking the line in the local store")?;
        Ok(Ok(found_revision(found)))
    }
}

/// Walks the line from the revision `form` names at the remote that `remote`, the storage
/// handle's endpoint, reaches, as [`find::revision_by_metadata_paged_from`] walks it through the
/// remote's caching context. The remote resolves the revision the walk starts at
/// ([`resolve_cached_start`]), and the walk begins from the state the resolve read. `None` where no
/// revision the walk read passes `test`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed connect, request or read, and `Internal` where neither the local store nor the remote
/// holds the state or the metadata of a revision on the line.
#[allow(clippy::manual_async_fn)]
fn find_remote<'a>(
    store: &'a StoreInternal,
    remote: &'a Arc<RemoteEndpoint>,
    walk: Walk,
    form: RevisionForm,
    test: MetadataTest<'a>,
) -> impl Future<Output = LocationAnswer<Option<Resolved>>> + 'a {
    async move {
        let cached = remote_cached_context(store, walk.repository, remote).await?;
        let service = revision_service(&cached).await?;
        let start = match resolve_cached_start(&cached, &service, form).await? {
            Ok(start) => start,
            Err(miss) => return Ok(Err(miss)),
        };
        let found = find::revision_by_metadata_paged_from(&cached, start, walk.depth, test)
            .await
            .forward::<RevisionGraphError>("walking the line at the remote")?;
        if let MetadataWalk::Missing(revision) = found {
            return Err(RevisionGraphError::internal(format!(
                "the remote holds no state or no metadata of revision {revision}, which is on \
                 the line"
            )));
        }
        Ok(Ok(found_revision(found)))
    }
}

/// The revision `walk` found, `None` where it found none.
fn found_revision(walk: MetadataWalk) -> Option<Resolved> {
    match walk {
        MetadataWalk::Found {
            revision: hash,
            number,
            branch,
        } => Some(Resolved {
            hash,
            number,
            branch,
        }),
        MetadataWalk::Absent | MetadataWalk::Missing(_) => None,
    }
}
