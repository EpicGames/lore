// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The revision history listing of a line only the remote holds.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::find::revision_by_number;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::history::HistoryOptions;
use lore_revision::revision::history::history_boxed;
use lore_transport::ProtocolError;

use crate::helper::recorded;
use crate::helper::setup_test_execution;
use crate::paged_remote::ServedLine;
use crate::paged_remote::anchors;
use crate::paged_remote::client_stores;
use crate::paged_remote::signature_of;
use crate::paged_remote::store_damaged;
use crate::paged_remote::thousand_pages;

/// The branch of the remote's line.
fn branch() -> BranchId {
    BranchId::from([7; 16])
}

/// Lists the history of the branch of the remote of `client`, at most `length` revisions. Answers
/// the revision numbers listed, newest first, and whether the listing succeeded.
async fn list(client: Arc<RepositoryContext>, length: u32) -> (Vec<u64>, bool) {
    let (listed, events) = recorded(
        LoreGlobalArgs::default(),
        history_boxed(
            client,
            HistoryOptions {
                revision: None,
                branch: Some("main".to_string()),
                date: 0,
                length,
                only_branch: false,
            },
        ),
    )
    .await;
    let numbers = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionHistoryEntry(entry) => Some(entry.revision_number),
            _ => None,
        })
        .collect();
    (numbers, listed.is_ok())
}

/// A long listing of a line only the remote holds reads its newest revision alone, then a page of
/// its own by hash signature, and keeps the pages below requested ahead by revision number: a
/// request a page, not a revision. The pages store every state and metadata blob of the line
/// locally, each metadata blob fetched once, the pages' fetches at once rather than one revision
/// at a time, and no state on its own. A second listing asks the remote's revision list and
/// storage nothing.
#[tokio::test]
async fn a_long_listing_reads_its_line_a_page_at_a_time_with_pages_ahead() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let remote = Arc::new(served.remote(&thousand_pages(line, true)));
            let stores = client_stores().await;
            let client = served.client(&stores, remote.clone());

            let (numbers, listed) = list(client.clone(), 1000).await;

            assert!(listed);
            assert_eq!(numbers, (1..=1000).rev().collect::<Vec<u64>>());
            assert_eq!(
                anchors(&remote),
                (
                    vec![signature_of(line, 1000), signature_of(line, 999)],
                    vec![899, 800, 700, 600, 500, 400, 300, 200, 100]
                )
            );
            assert_eq!(remote.lists(), 11);
            assert_eq!(served.states_asked(), 0);
            assert_eq!(served.metadata_asked(), 1000);
            assert_eq!(served.storage.gets(), 1000);
            assert!(served.storage.peak() > 1, "{}", served.storage.peak());
            assert_eq!(served.stored_in(&client).await, (true, true));

            let (again, listed) = list(client, 1000).await;

            assert!(listed);
            assert_eq!(again, numbers);
            assert_eq!(remote.lists(), 11);
            assert_eq!(served.storage.gets(), 1000);
        })
        .await;
}

/// A listing over a line whose states the local store holds, as a find by number leaves them,
/// without their metadata, reads the line's pages again for the metadata: the pages' fetches at
/// once rather than a blob a request.
#[tokio::test]
async fn a_listing_over_states_stored_without_metadata_reads_their_pages() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let mut pages = thousand_pages(line, false);
            pages.extend(thousand_pages(line, true).into_iter().skip(1).take(2));
            let remote = Arc::new(served.remote(&pages));
            let stores = client_stores().await;
            let client = served.client(&stores, remote.clone());
            LORE_CONTEXT
                .scope(
                    setup_test_execution(),
                    revision_by_number(client.clone(), branch(), Hash::default(), 1),
                )
                .await
                .expect("the line holds revision number 1");
            assert_eq!(served.stored_in(&client).await, (true, false));
            assert_eq!(served.storage.peak(), 1);
            let lists = remote.lists();

            let (numbers, listed) = list(client.clone(), 1000).await;

            assert!(listed);
            assert_eq!(numbers, (1..=1000).rev().collect::<Vec<u64>>());
            assert_eq!(remote.lists(), lists + 11);
            assert_eq!(served.states_asked(), 0);
            assert_eq!(served.metadata_asked(), 1000);
            assert!(served.storage.peak() > 1, "{}", served.storage.peak());
            assert_eq!(served.stored_in(&client).await, (true, true));
        })
        .await;
}

/// Pages cache the metadata each listed state names, not the hash its page item claims, so a
/// listing whose items claim other metadata reads each page once, and fetches each revision's own
/// metadata once.
#[tokio::test]
async fn a_listing_whose_items_claim_other_metadata_caches_the_metadata_of_their_states() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let claimed = vec![Hash::from([0xEE; 32]); line.len()];
            let remote = Arc::new(crate::paged_remote::served_remote(
                branch(),
                line,
                &claimed,
                &thousand_pages(line, true),
            ));
            let stores = client_stores().await;
            let client = served.client(&stores, remote.clone());

            let (numbers, listed) = list(client.clone(), 1000).await;

            assert!(listed);
            assert_eq!(numbers.len(), 1000);
            assert_eq!(remote.lists(), 11);
            assert_eq!(served.states_asked(), 0);
            assert_eq!(served.metadata_asked(), 1000);
            assert_eq!(served.stored_in(&client).await, (true, true));
        })
        .await;
}

/// A listing over a remote that lists the line's pages but serves no metadata but that of the
/// revision its pager reads the branch from asks for each page once, not once a revision, still
/// requests pages ahead, and reports every revision.
#[tokio::test]
async fn a_listing_whose_pages_cannot_cache_their_metadata_reads_each_page_once() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::serving(branch(), 1000, 0, |metadata| {
                crate::immutable::serving::Serving::alone(metadata[899])
            })
            .await;
            let line = &served.line;
            let remote = Arc::new(served.remote(&thousand_pages(line, true)));
            let stores = client_stores().await;

            let (numbers, listed) = list(served.client(&stores, remote.clone()), 1000).await;

            assert!(listed);
            assert_eq!(numbers, (1..=1000).rev().collect::<Vec<u64>>());
            assert_eq!(
                anchors(&remote),
                (
                    vec![signature_of(line, 1000), signature_of(line, 999)],
                    vec![899, 800, 700, 600, 500, 400, 300, 200, 100]
                )
            );
            assert_eq!(remote.lists(), 11);
            assert_eq!(served.states_asked(), 0);
        })
        .await;
}

/// Lists the history of the branch of the remote of `client`, at most `length` revisions. Answers
/// the revision numbers listed, newest first, each with how many metadata entries the listing
/// reported of it, and whether the listing succeeded.
async fn list_with_metadata(
    client: Arc<RepositoryContext>,
    length: u32,
) -> (Vec<(u64, usize)>, bool) {
    let (listed, events) = recorded(
        LoreGlobalArgs::default(),
        history_boxed(
            client,
            HistoryOptions {
                revision: None,
                branch: Some("main".to_string()),
                date: 0,
                length,
                only_branch: false,
            },
        ),
    )
    .await;
    let mut reported: Vec<(u64, usize)> = Vec::new();
    for event in &events {
        match event {
            LoreEvent::RevisionHistoryEntry(entry) => reported.push((entry.revision_number, 0)),
            LoreEvent::Metadata(_) => {
                if let Some((_, entries)) = reported.last_mut() {
                    *entries += 1;
                }
            }
            _ => {}
        }
    }
    (reported, listed.is_ok())
}

/// A listing whose client stores the newest revision's state damaged, on a client that tells a
/// failed local read apart from a miss, reads the state again with the remote in reach, and
/// reports the revision with its metadata.
#[tokio::test]
async fn a_listing_over_a_damaged_local_state_reads_it_again_from_the_remote() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let remote = Arc::new(served.remote(&thousand_pages(line, true)));
            let stores = client_stores().await;
            let client = served.strict_client(&stores, remote);
            store_damaged(&client, line[999].signature).await;

            let (reported, listed) = list_with_metadata(client, 2).await;

            assert!(listed);
            assert_eq!(reported, [(1000, 3), (999, 3)]);
        })
        .await;
}

/// A listing whose client stores the newest revision's metadata damaged, on a client that tells a
/// failed local read apart from a miss, reads the metadata again with the remote in reach, and
/// reports the revision with it.
#[tokio::test]
async fn a_listing_over_damaged_local_metadata_reads_it_again_from_the_remote() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let remote = Arc::new(served.remote(&thousand_pages(line, true)));
            let stores = client_stores().await;
            let client = served.strict_client(&stores, remote);
            store_damaged(&client, served.metadata[999]).await;

            let (reported, listed) = list_with_metadata(client, 2).await;

            assert!(listed);
            assert_eq!(reported, [(1000, 3), (999, 3)]);
        })
        .await;
}

/// A listing within its first pages requests nothing ahead, and reads the line no further down
/// than its length: only the metadata of the revisions it lists is fetched.
#[tokio::test]
async fn a_short_listing_requests_no_pages_ahead() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 1000, 0).await;
            let line = &served.line;
            let remote = Arc::new(served.remote(&thousand_pages(line, true)));
            let stores = client_stores().await;

            let (numbers, listed) = list(served.client(&stores, remote.clone()), 5).await;

            assert!(listed);
            assert_eq!(numbers, [1000, 999, 998, 997, 996]);
            assert_eq!(
                anchors(&remote),
                (
                    vec![signature_of(line, 1000), signature_of(line, 999)],
                    Vec::new()
                )
            );
            assert_eq!(served.states_asked(), 0);
            assert_eq!(served.metadata_asked(), 5);
        })
        .await;
}

/// Where the remote refuses to list the line, the listing reads each revision and its metadata on
/// its own.
#[tokio::test]
async fn a_listing_the_remote_refuses_to_page_reads_each_revision_on_its_own() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let served = ServedLine::new(branch(), 20, 0).await;
            let line = &served.line;
            let remote = Arc::new(
                served
                    .remote(&[])
                    .failing(signature_of(line, 20), ProtocolError::internal("refused")),
            );
            let stores = client_stores().await;

            let (numbers, listed) = list(served.client(&stores, remote.clone()), 20).await;

            assert!(listed);
            assert_eq!(numbers, (1..=20).rev().collect::<Vec<u64>>());
            assert_eq!(remote.lists(), 1);
            assert_eq!(served.states_asked(), 20);
            assert_eq!(served.metadata_asked(), 20);
        })
        .await;
}
