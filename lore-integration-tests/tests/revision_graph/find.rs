// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `revision_find_key` and `revision_find_value` against Lore Server: the one location each call
//! walks under each flag, its record and location complete event, the typed match of a value, a
//! walk that ends without a match, and the states and metadata a walk at the remote stores in the
//! local store for the next.

use std::sync::atomic::Ordering;

use lore_base::error::RevisionNotFound;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreBranchLocation;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreString;

use super::support::*;
use crate::common::net_common::close_handle;
use crate::common::net_common::open_handle;

/// The key the revisions of [`tagged_line`] are tagged with.
const BUILD: &str = "build";

/// Commits a line of five revisions on the default branch of `f`, the second tagged with the
/// number 25 and the fourth with the text `26` under [`BUILD`], and publishes its latest. Returns
/// the line, oldest first.
async fn tagged_line(f: &Fixture) -> [Hash; 5] {
    let first = seed_main(f).await;
    let commit = |parent, tag: Option<LoreMetadata>| async move {
        match tag {
            Some(value) => {
                commit_tagged_on(
                    f.store,
                    f.repository,
                    f.default_branch,
                    parent,
                    (BUILD, value),
                )
                .await
            }
            None => commit_on(f.store, f.repository, f.default_branch, parent).await,
        }
    };
    let second = commit(first, Some(LoreMetadata::Numeric(25))).await;
    let third = commit(second, None).await;
    let fourth = commit(third, Some(LoreMetadata::String(LoreString::from("26")))).await;
    let fifth = commit(fourth, None).await;
    publish(f, f.default_branch, fifth).await;
    [first, second, third, fourth, fifth]
}

/// The location, hash, number and branch of each revision record among `events`, in order.
fn found(events: &[LoreEvent]) -> Vec<(LoreBranchLocation, Hash, u64, BranchId)> {
    revision_records(events)
        .into_iter()
        .map(|record| {
            (
                record.location,
                record.revision_hash,
                record.revision_number,
                record.branch,
            )
        })
        .collect()
}

/// A find walks the remote with no flag and under `remote`, and the local store under `local` and
/// `offline`, each reporting the newest revision holding the key and the one location's complete
/// event; a value finds the revision holding it with its type.
#[tokio::test]
async fn a_find_walks_one_location_under_each_flag() {
    let f = fixture().await;
    let line = tagged_line(&f).await;
    let offline = LoreGlobalArgs {
        offline: 1,
        ..graph_globals()
    };

    for (globals, location) in [
        (graph_globals(), LoreBranchLocation::Remote),
        (
            graph_globals_at(LoreBranchLocation::Remote),
            LoreBranchLocation::Remote,
        ),
        (
            graph_globals_at(LoreBranchLocation::Local),
            LoreBranchLocation::Local,
        ),
        (offline, LoreBranchLocation::Local),
    ] {
        let from = latest(f.default_branch);
        let (status, events) = find_key(&f, f.store, globals.clone(), from, BUILD, 0).await;
        let (value_status, value_events) = find_value(
            &f,
            f.store,
            globals,
            from,
            (BUILD, LoreMetadata::Numeric(25)),
            0,
        )
        .await;

        assert_eq!((status, value_status), (0, 0), "{location:?}");
        assert_eq!(found(&events), [(location, line[3], 4, f.default_branch)]);
        assert_eq!(location_outcomes(&events), [(location, 1, 0)]);
        assert_eq!(
            found(&value_events),
            [(location, line[1], 2, f.default_branch)]
        );
    }
    f.close().await;
}

/// A walk that reads its depth, or reaches the start of the line, without a match fails the call
/// with `RevisionNotFound`, its location complete event reporting no record and no error; a depth
/// that reaches the match finds it, and the text `25` does not match the number 25.
#[tokio::test]
async fn a_find_without_a_match_fails_revision_not_found() {
    let f = fixture().await;
    let line = tagged_line(&f).await;
    let remote = graph_globals_at(LoreBranchLocation::Remote);

    let shallow = find_key(
        &f,
        f.store,
        remote.clone(),
        latest(f.default_branch),
        BUILD,
        1,
    )
    .await;
    let deep = find_key(
        &f,
        f.store,
        remote.clone(),
        latest(f.default_branch),
        BUILD,
        2,
    )
    .await;
    let text = find_value(
        &f,
        f.store,
        remote.clone(),
        latest(f.default_branch),
        (BUILD, LoreMetadata::String(LoreString::from("25"))),
        0,
    )
    .await;
    let below = find_key(&f, f.store, remote, by_hash(line[0]), BUILD, 0).await;

    for (status, events) in [&shallow, &text, &below] {
        assert_eq!(*status, RevisionNotFound::FFI_CODE);
        assert!(found(events).is_empty());
        assert_eq!(
            location_outcomes(events),
            [(LoreBranchLocation::Remote, 0, 0)]
        );
    }
    assert_eq!(deep.0, 0);
    assert_eq!(
        found(&deep.1),
        [(LoreBranchLocation::Remote, line[3], 4, f.default_branch)]
    );
    f.close().await;
}

/// A find at the remote through a handle whose local store holds nothing of the line fetches the
/// states and metadata it reads from the server and stores them, so a later find, from the same
/// start or from a hash below it, reads from the server only what a resolve of its start reads
/// there.
#[tokio::test]
async fn a_second_find_reads_what_the_first_stored() {
    let f = fixture().await;
    let line = tagged_line(&f).await;
    let fresh = open_handle(Some(&f.url)).await;
    let remote = graph_globals_at(LoreBranchLocation::Remote);
    let gets = || f.server_gets.load(Ordering::SeqCst);
    let before = gets();

    let first = find_key(
        &f,
        fresh,
        remote.clone(),
        latest(f.default_branch),
        "absent",
        0,
    )
    .await;
    let fetched = gets() - before;
    let mut costs = Vec::new();
    for from in [latest(f.default_branch), by_hash(line[3])] {
        let start = gets();
        let (resolved, _) = resolve_revision(&f, fresh, remote.clone(), from).await;
        let resolve_cost = gets() - start;
        let (status, _) = find_key(&f, fresh, remote.clone(), from, "absent", 0).await;
        costs.push((
            resolved,
            status,
            gets() - start - resolve_cost,
            resolve_cost,
        ));
    }
    close_handle(fresh).await;

    assert_eq!(first.0, RevisionNotFound::FFI_CODE);
    assert!(fetched > 0, "the first find reads from the server");
    for (resolved, status, find_cost, resolve_cost) in costs {
        assert_eq!((resolved, status), (0, RevisionNotFound::FFI_CODE));
        assert_eq!(
            find_cost, resolve_cost,
            "a later find reads what a resolve reads"
        );
        assert!(find_cost < fetched);
    }
    f.close().await;
}
