// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore::interface::LoreGlobalArgs;
use lore::revision_graph::LoreRevisionIdentifier;
use lore::revision_graph::locations::local_read_context;
use lore::revision_graph::locations::local_write_context;
use lore::revision_graph::revision_find::LoreRevisionGraphRevisionFindKeyArgs;
use lore::revision_graph::revision_find::LoreRevisionGraphRevisionFindValueArgs;
use lore::revision_graph::revision_find::revision_find_key;
use lore::revision_graph::revision_find::revision_find_value;
use lore::storage::handle;
use lore::storage::handle::LoreStore;
use lore_base::error::BranchNotFound;
use lore_base::error::InvalidArguments;
use lore_base::error::NoRemote;
use lore_base::error::Oversized;
use lore_base::error::RevisionNotFound;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_error_set::Internal;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::event::LoreEvent;
use lore_revision::immutable;
use lore_revision::interface::LoreBranchLocation;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreString;
use lore_revision::metadata::METADATA_MAX_SIZE;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::write_state_revision;
use lore_transport::test_util::MemoryPeer;

use crate::call::test_support::recording_callback;
use crate::call::test_support::take_without_log_lines;
use crate::revision_graph::support::by_hash;
use crate::revision_graph::support::close_handle;
use crate::revision_graph::support::create;
use crate::revision_graph::support::hash;
use crate::revision_graph::support::in_setup_context;
use crate::revision_graph::support::latest;
use crate::revision_graph::support::location_outcomes;
use crate::revision_graph::support::new_branch;
use crate::revision_graph::support::new_repository;
use crate::revision_graph::support::numbered;
use crate::revision_graph::support::open_in_memory_handle;
use crate::revision_graph::support::remote_only_line;
use crate::revision_graph::support::revision_records;
use crate::revision_graph::support::store_over_remote_line;

/// The `id` every call in this file passes.
const CALL_ID: u64 = 31;

/// The key the metadata of [`line_metadata`] holds with values of several types.
const BUILD: &str = "build";

/// The key the metadata of [`line_metadata`] holds with a Boolean value.
const FLAG: &str = "flag";

/// The metadata of a line of five revisions on `branch`, oldest first, each naming the branch:
/// the first holds [`BUILD`] as the text `25`, the third as the number 25, and the fourth holds
/// [`FLAG`] as a Boolean stored as 2.
fn line_metadata(branch: BranchId) -> Vec<Metadata> {
    (1..=5)
        .map(|number| {
            let mut metadata = Metadata::new();
            metadata.set_branch(branch).expect("sets the branch");
            match number {
                1 => metadata.set_string(BUILD, "25").expect("sets the text"),
                3 => metadata.set_u64(BUILD, 25).expect("sets the number"),
                4 => {
                    metadata
                        .set_typed(FLAG, &[2], MetadataType::Boolean)
                        .expect("sets the flag");
                }
                _ => {}
            }
            metadata
        })
        .collect()
}

/// Writes a line with `metadata` in turn through `write`, numbered from 1, makes its newest
/// revision the latest of `branch`, and returns it oldest first.
async fn write_local_line(
    write: &Arc<RepositoryContext>,
    branch: BranchId,
    metadata: &[Metadata],
) -> Vec<Hash> {
    in_setup_context(async {
        let mut line = Vec::with_capacity(metadata.len());
        let mut parent = Hash::default();
        for (index, metadata) in metadata.iter().enumerate() {
            let metadata = metadata
                .serialize(write.clone())
                .await
                .expect("writes the metadata");
            parent = write_state_revision(write, parent, index as u64 + 1, metadata).await;
            line.push(parent);
        }
        create(
            write,
            branch,
            "main",
            "ana",
            Vec::new(),
            parent,
            BranchLatestStatus::Convergent,
        )
        .await;
        line
    })
    .await
}

/// A handle without a remote whose local store holds the line of [`line_metadata`] on a new
/// branch. Returns the handle, the repository, the branch and the line, oldest first.
async fn local_handle() -> (LoreStore, Partition, BranchId, Vec<Hash>) {
    let (store, handle) = open_in_memory_handle().await;
    let repository = new_repository();
    let branch = new_branch();
    let write = local_write_context(&store, repository);
    let line = write_local_line(&write, branch, &line_metadata(branch)).await;
    (handle, repository, branch, line)
}

/// A handle whose remote alone holds the line of [`line_metadata`] on a new branch, in `peer`.
/// Returns the handle, its store, the repository, the branch and the line, oldest first.
async fn remote_handle(
    peer: &Arc<MemoryPeer>,
) -> (
    LoreStore,
    Arc<lore::storage::store::StoreInternal>,
    Partition,
    BranchId,
    Vec<Hash>,
) {
    let repository = new_repository();
    let branch = new_branch();
    let (line, page) = remote_only_line(peer, repository, &line_metadata(branch)).await;
    let (store, _) = store_over_remote_line(repository, branch, peer, page).await;
    let store = Arc::new(store);
    (
        handle::register(store.clone()),
        store,
        repository,
        branch,
        line,
    )
}

/// Globals with the `local` flag.
fn local_flag() -> LoreGlobalArgs {
    LoreGlobalArgs {
        local: 1,
        ..Default::default()
    }
}

/// Globals with the `offline` flag.
fn offline_flag() -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 1,
        ..Default::default()
    }
}

/// Globals with the `remote` flag.
fn remote_flag() -> LoreGlobalArgs {
    LoreGlobalArgs {
        remote: 1,
        ..Default::default()
    }
}

/// Runs `revision_find_key` on `store` for `key` from `from` in `repository`, reading at most
/// `depth` revisions, under `globals`. Returns its status and the events it sent other than log
/// lines.
async fn find_key(
    globals: LoreGlobalArgs,
    store: LoreStore,
    repository: Partition,
    from: LoreRevisionIdentifier,
    key: &str,
    depth: u32,
) -> (i32, Vec<LoreEvent>) {
    let (events, callback) = recording_callback();
    let status = revision_find_key(
        globals,
        LoreRevisionGraphRevisionFindKeyArgs {
            id: CALL_ID,
            store,
            repository,
            from,
            key: LoreString::from_str(key),
            depth,
        },
        callback,
    )
    .await;
    (status, take_without_log_lines(&events))
}

/// Runs `revision_find_value` on `store` for `key` with `value` from `from` in `repository`,
/// reading at most `depth` revisions, under `globals`. Returns its status and the events it sent
/// other than log lines.
async fn find_value(
    globals: LoreGlobalArgs,
    store: LoreStore,
    repository: Partition,
    from: LoreRevisionIdentifier,
    key: &str,
    value: LoreMetadata,
) -> (i32, Vec<LoreEvent>) {
    let (events, callback) = recording_callback();
    let status = revision_find_value(
        globals,
        LoreRevisionGraphRevisionFindValueArgs {
            id: CALL_ID,
            store,
            repository,
            from,
            key: LoreString::from_str(key),
            value,
            depth: 0,
        },
        callback,
    )
    .await;
    (status, take_without_log_lines(&events))
}

/// The revision records of `events` as (location, hash, number, branch), each echoing the call's
/// id.
fn found(events: &[LoreEvent]) -> Vec<(LoreBranchLocation, Hash, u64, BranchId)> {
    revision_records(events)
        .into_iter()
        .map(|record| {
            assert_eq!(record.id, CALL_ID);
            (
                record.location,
                record.revision_hash,
                record.revision_number,
                record.branch,
            )
        })
        .collect()
}

/// A find of a key reports the newest revision on the line whose metadata holds it, whatever its
/// type, as one record of the local store followed by its location complete event.
#[tokio::test]
async fn find_key_reports_the_newest_revision_holding_the_key() {
    let (handle, repository, branch, line) = local_handle().await;

    for (key, number) in [(BUILD, 3), (FLAG, 4)] {
        let (status, events) = find_key(
            LoreGlobalArgs::default(),
            handle,
            repository,
            latest(branch),
            key,
            0,
        )
        .await;

        assert_eq!(status, 0, "{key}");
        assert_eq!(
            found(&events),
            [(
                LoreBranchLocation::Local,
                line[number - 1],
                number as u64,
                branch
            )],
            "{key}"
        );
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Local, 1, 0)],
            "{key}"
        );
    }
    close_handle(handle).await;
}

/// A find of a value matches the stored type and the value both: the text `25` and the number 25
/// find different revisions, and any non-zero Boolean byte is true.
#[tokio::test]
async fn find_value_matches_the_type_and_the_value() {
    let (handle, repository, branch, line) = local_handle().await;

    for (key, value, number) in [
        (BUILD, LoreMetadata::String(LoreString::from_str("25")), 1),
        (BUILD, LoreMetadata::Numeric(25), 3),
        (FLAG, LoreMetadata::Boolean(1), 4),
        (FLAG, LoreMetadata::Boolean(9), 4),
    ] {
        let (status, events) = find_value(
            LoreGlobalArgs::default(),
            handle,
            repository,
            latest(branch),
            key,
            value.clone(),
        )
        .await;

        assert_eq!(status, 0, "{value:?}");
        assert_eq!(
            found(&events),
            [(
                LoreBranchLocation::Local,
                line[number - 1],
                number as u64,
                branch
            )],
            "{value:?}"
        );
    }
    for (key, value) in [
        (BUILD, LoreMetadata::Numeric(26)),
        (BUILD, LoreMetadata::String(LoreString::from_str("26"))),
        (BUILD, LoreMetadata::Binary(Default::default())),
        (FLAG, LoreMetadata::Boolean(0)),
        (FLAG, LoreMetadata::Numeric(2)),
    ] {
        let (status, events) = find_value(
            LoreGlobalArgs::default(),
            handle,
            repository,
            latest(branch),
            key,
            value.clone(),
        )
        .await;

        assert_eq!(status, RevisionNotFound::FFI_CODE, "{value:?}");
        assert!(found(&events).is_empty(), "{value:?}");
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Local, 0, 0)],
            "{value:?}"
        );
    }
    close_handle(handle).await;
}

/// The walk starts at the revision each form of the identifier names: a branch's latest, a number
/// on a branch, and a hash, the start itself included.
#[tokio::test]
async fn the_walk_starts_at_each_form_of_the_identifier() {
    let (handle, repository, branch, line) = local_handle().await;

    for (from, number) in [
        (latest(branch), 3),
        (numbered(branch, 2), 1),
        (numbered(branch, 3), 3),
        (by_hash(line[1]), 1),
        (by_hash(line[3]), 3),
    ] {
        let (status, events) = find_key(
            LoreGlobalArgs::default(),
            handle,
            repository,
            from,
            BUILD,
            0,
        )
        .await;

        assert_eq!(status, 0, "{from:?}");
        assert_eq!(
            found(&events),
            [(
                LoreBranchLocation::Local,
                line[number - 1],
                number as u64,
                branch
            )],
            "{from:?}"
        );
    }
    close_handle(handle).await;
}

/// A walk that reaches the start of the line or reads its depth without a match fails the call
/// with `RevisionNotFound`: no record, and a location complete event with no error. A depth that
/// reaches the match finds it.
#[tokio::test]
async fn no_match_fails_revision_not_found() {
    let (handle, repository, branch, line) = local_handle().await;

    for (key, depth, status) in [
        ("absent", 0, RevisionNotFound::FFI_CODE),
        (BUILD, 2, RevisionNotFound::FFI_CODE),
        (BUILD, 3, 0),
    ] {
        let (code, events) = find_key(
            LoreGlobalArgs::default(),
            handle,
            repository,
            latest(branch),
            key,
            depth,
        )
        .await;

        assert_eq!(code, status, "{key} at depth {depth}");
        let records = u64::from(status == 0);
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Local, records, 0)],
            "{key} at depth {depth}"
        );
        if status == 0 {
            assert_eq!(found(&events)[0].1, line[2]);
        }
    }
    close_handle(handle).await;
}

/// An empty key, and a malformed identifier, fail the call with `InvalidArguments` before it
/// consults a location: no location complete event, and no `NoRemote` for the `remote` flag on a
/// handle without a remote.
#[tokio::test]
async fn invalid_arguments_fail_before_any_location() {
    let (handle, repository, branch, line) = local_handle().await;
    let malformed = LoreRevisionIdentifier {
        hash: line[0],
        branch,
        revision_number: 0,
    };

    for globals in [LoreGlobalArgs::default(), remote_flag()] {
        for (from, key) in [(latest(branch), ""), (malformed, BUILD)] {
            let (status, events) =
                find_key(globals.clone(), handle, repository, from, key, 0).await;

            assert_eq!(status, InvalidArguments::FFI_CODE, "{key:?}");
            assert!(location_outcomes(&events, CALL_ID).is_empty(), "{key:?}");
        }
        let (status, events) = find_value(
            globals.clone(),
            handle,
            repository,
            latest(branch),
            "",
            LoreMetadata::Numeric(25),
        )
        .await;
        assert_eq!(status, InvalidArguments::FFI_CODE);
        assert!(location_outcomes(&events, CALL_ID).is_empty());
    }
    close_handle(handle).await;
}

/// A start the location doesn't hold fails the call with that miss's error and no record: an
/// unknown branch with `BranchNotFound`, and a number past the latest or a hash the store lacks
/// with `RevisionNotFound`.
#[tokio::test]
async fn a_start_the_location_lacks_fails_with_its_miss() {
    let (handle, repository, branch, _) = local_handle().await;

    for (from, status) in [
        (latest(new_branch()), BranchNotFound::FFI_CODE),
        (numbered(branch, 9), RevisionNotFound::FFI_CODE),
        (by_hash(hash(3)), RevisionNotFound::FFI_CODE),
    ] {
        let (code, events) = find_key(
            LoreGlobalArgs::default(),
            handle,
            repository,
            from,
            BUILD,
            0,
        )
        .await;

        assert_eq!(code, status, "{from:?}");
        assert!(found(&events).is_empty(), "{from:?}");
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Local, 0, 0)],
            "{from:?}"
        );
    }
    close_handle(handle).await;
}

/// A local walk that reaches a revision whose state or metadata the store lacks ends without a
/// match.
#[tokio::test]
async fn a_local_walk_through_what_the_store_lacks_finds_nothing() {
    let (store, handle) = open_in_memory_handle().await;
    let repository = new_repository();
    let write = local_write_context(&store, repository);
    let line = in_setup_context(async {
        let below = write_state_revision(&write, hash(4), 3, Hash::default()).await;
        let above = write_state_revision(&write, below, 4, hash(5)).await;
        [below, above]
    })
    .await;

    for start in line {
        let (status, events) = find_key(
            LoreGlobalArgs::default(),
            handle,
            repository,
            by_hash(start),
            BUILD,
            0,
        )
        .await;

        assert_eq!(status, RevisionNotFound::FFI_CODE);
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Local, 0, 0)]
        );
    }
    close_handle(handle).await;
}

/// On a handle with a remote, a find walks the remote alone under the `remote` flag and with no
/// flag, and the local store alone under `local` and `offline`, each sending the one location's
/// record and complete event. Each location walks its own line of the branch.
#[tokio::test]
async fn a_find_walks_one_location_under_each_flag() {
    let peer = MemoryPeer::new();
    let (handle, store, repository, branch, remote_line) = remote_handle(&peer).await;
    let write = local_write_context(&store, repository);
    let mut local_metadata = line_metadata(branch);
    local_metadata.truncate(3);
    local_metadata[2] = line_metadata(branch).remove(1);
    let local_line = write_local_line(&write, branch, &local_metadata).await;

    for (globals, location, revision) in [
        (
            LoreGlobalArgs::default(),
            LoreBranchLocation::Remote,
            remote_line[2],
        ),
        (remote_flag(), LoreBranchLocation::Remote, remote_line[2]),
        (local_flag(), LoreBranchLocation::Local, local_line[0]),
        (offline_flag(), LoreBranchLocation::Local, local_line[0]),
    ] {
        let (status, events) =
            find_key(globals, handle, repository, latest(branch), BUILD, 0).await;

        assert_eq!(status, 0, "{location:?}");
        let number = if location == LoreBranchLocation::Remote {
            3
        } else {
            1
        };
        assert_eq!(found(&events), [(location, revision, number, branch)]);
        assert_eq!(location_outcomes(&events, CALL_ID), [(location, 1, 0)]);
    }
    close_handle(handle).await;
}

/// On a handle without a remote, a find with no flag walks the local store, and one under the
/// `remote` flag fails with `NoRemote` before any location.
#[tokio::test]
async fn without_a_remote_a_find_walks_the_local_store() {
    let (handle, repository, branch, line) = local_handle().await;

    let (status, events) = find_key(
        LoreGlobalArgs::default(),
        handle,
        repository,
        latest(branch),
        BUILD,
        0,
    )
    .await;
    let (refused, refused_events) =
        find_key(remote_flag(), handle, repository, latest(branch), BUILD, 0).await;
    close_handle(handle).await;

    assert_eq!(status, 0);
    assert_eq!(
        found(&events),
        [(LoreBranchLocation::Local, line[2], 3, branch)]
    );
    assert_eq!(refused, NoRemote::FFI_CODE);
    assert!(location_outcomes(&refused_events, CALL_ID).is_empty());
}

/// A find at the remote starts at each form of the identifier as the remote resolves it, and finds
/// a value with its type there.
#[tokio::test]
async fn a_remote_find_starts_at_each_form_of_the_identifier() {
    let peer = MemoryPeer::new();
    let (handle, _store, repository, branch, line) = remote_handle(&peer).await;

    for (from, number) in [
        (latest(branch), 3),
        (numbered(branch, 2), 1),
        (by_hash(line[3]), 3),
    ] {
        let (status, events) = find_key(remote_flag(), handle, repository, from, BUILD, 0).await;

        assert_eq!(status, 0, "{from:?}");
        assert_eq!(
            found(&events),
            [(
                LoreBranchLocation::Remote,
                line[number - 1],
                number as u64,
                branch
            )],
            "{from:?}"
        );
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Remote, 1, 0)]
        );
    }
    let (status, events) = find_value(
        remote_flag(),
        handle,
        repository,
        latest(branch),
        BUILD,
        LoreMetadata::String(LoreString::from_str("25")),
    )
    .await;
    assert_eq!(status, 0);
    assert_eq!(
        found(&events),
        [(LoreBranchLocation::Remote, line[0], 1, branch)]
    );
    close_handle(handle).await;
}

/// A remote find with no match, or a start the remote lacks, fails with `RevisionNotFound` and no
/// record, its location complete event carrying no error.
#[tokio::test]
async fn a_remote_find_without_a_match_fails_revision_not_found() {
    let peer = MemoryPeer::new();
    let (handle, _store, repository, branch, _) = remote_handle(&peer).await;

    for (from, key) in [(latest(branch), "absent"), (by_hash(hash(6)), BUILD)] {
        let (status, events) = find_key(remote_flag(), handle, repository, from, key, 0).await;

        assert_eq!(status, RevisionNotFound::FFI_CODE, "{key}");
        assert!(found(&events).is_empty());
        assert_eq!(
            location_outcomes(&events, CALL_ID),
            [(LoreBranchLocation::Remote, 0, 0)]
        );
    }
    close_handle(handle).await;
}

/// A remote walk stores the states and the metadata it reads in the local store, and a second
/// find from the same start fetches none of them again.
#[tokio::test]
async fn a_remote_find_stores_what_it_fetches() {
    let peer = MemoryPeer::new();
    let repository = new_repository();
    let branch = new_branch();
    let (line, page) = remote_only_line(&peer, repository, &line_metadata(branch)).await;
    let read: Vec<(u64, Hash, Hash)> = page[..3]
        .iter()
        .map(|item| (item.number, item.signature, item.metadata))
        .collect();
    let (store, _) = store_over_remote_line(repository, branch, &peer, page).await;
    let store = Arc::new(store);
    let handle = handle::register(store.clone());
    let local = local_read_context(&store, repository);

    let (status, _) = find_key(remote_flag(), handle, repository, latest(branch), BUILD, 0).await;
    let fetched = peer.gets();
    let (again, events) =
        find_key(remote_flag(), handle, repository, latest(branch), BUILD, 0).await;
    close_handle(handle).await;

    assert_eq!((status, again), (0, 0));
    assert!(fetched > 0, "the first find fetches from the remote");
    assert_eq!(found(&events)[0].1, line[2]);
    assert_eq!(peer.gets(), fetched, "the second find fetches nothing");
    for &(number, state, metadata) in &read {
        for hash in [state, metadata] {
            assert!(
                immutable::is_stored_local(local.clone(), Address::zero_context_hash(hash)).await,
                "revision {number}"
            );
        }
    }
}

/// A remote walk that reaches a revision whose metadata neither the local store nor the remote
/// holds fails the remote location with `Internal`.
#[tokio::test]
async fn a_remote_walk_through_metadata_no_store_holds_fails_internal() {
    let peer = MemoryPeer::new();
    let repository = new_repository();
    let branch = new_branch();
    let mut metadata = line_metadata(branch);
    metadata.truncate(2);
    let (line, page) = remote_only_line(&peer, repository, &metadata).await;
    let lost = Address::zero_context_hash(page[0].metadata);
    let survivor = MemoryPeer::new();
    for address in peer.addresses() {
        if address != lost {
            let (fragment, payload) = peer.held(&address).expect("the peer holds it");
            lore_transport::Storage::put(&*survivor, 0, address, fragment, payload)
                .await
                .expect("the peer keeps it");
        }
    }
    let (store, _) = store_over_remote_line(repository, branch, &survivor, page).await;
    let handle = handle::register(Arc::new(store));

    let (status, events) = find_key(
        remote_flag(),
        handle,
        repository,
        by_hash(line[1]),
        "absent",
        0,
    )
    .await;
    close_handle(handle).await;

    assert_eq!(status, Internal::FFI_CODE);
    assert_eq!(
        location_outcomes(&events, CALL_ID),
        [(LoreBranchLocation::Remote, 0, Internal::FFI_CODE)]
    );
}

/// A metadata blob larger than revision metadata may be, below the start of the walk, fails the
/// call with `Oversized`, its location complete event carrying the code.
#[tokio::test]
async fn an_oversized_metadata_blob_below_the_start_fails_oversized() {
    let (store, handle) = open_in_memory_handle().await;
    let repository = new_repository();
    let branch = new_branch();
    let write = local_write_context(&store, repository);
    in_setup_context(async {
        let oversized = immutable::write(
            write.clone(),
            Default::default(),
            bytes::Bytes::from(vec![0u8; METADATA_MAX_SIZE + 1]),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("writes the blob")
        .hash;
        let below = write_state_revision(&write, Hash::default(), 1, oversized).await;
        let metadata = line_metadata(branch)
            .remove(1)
            .serialize(write.clone())
            .await
            .expect("writes the metadata");
        let latest = write_state_revision(&write, below, 2, metadata).await;
        create(
            &write,
            branch,
            "main",
            "ana",
            Vec::new(),
            latest,
            BranchLatestStatus::Convergent,
        )
        .await;
    })
    .await;

    let (status, events) = find_key(
        LoreGlobalArgs::default(),
        handle,
        repository,
        latest(branch),
        BUILD,
        0,
    )
    .await;
    close_handle(handle).await;

    assert_eq!(status, Oversized::FFI_CODE);
    assert_eq!(
        location_outcomes(&events, CALL_ID),
        [(LoreBranchLocation::Local, 0, Oversized::FFI_CODE)]
    );
}

/// A remote find reads at most its depth of revisions: a match one revision past the depth is not
/// found, and one at the depth is.
#[tokio::test]
async fn a_remote_find_reads_at_most_its_depth() {
    let peer = MemoryPeer::new();
    let (handle, _store, repository, branch, line) = remote_handle(&peer).await;

    let (short, short_events) =
        find_key(remote_flag(), handle, repository, latest(branch), BUILD, 2).await;
    let (reached, reached_events) =
        find_key(remote_flag(), handle, repository, latest(branch), BUILD, 3).await;
    close_handle(handle).await;

    assert_eq!((short, reached), (RevisionNotFound::FFI_CODE, 0));
    assert!(found(&short_events).is_empty());
    assert_eq!(
        found(&reached_events),
        [(LoreBranchLocation::Remote, line[2], 3, branch)]
    );
}
