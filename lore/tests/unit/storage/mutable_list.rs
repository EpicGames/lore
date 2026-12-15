// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `mutable_list` over a local store whose listing gives up part way.

use std::sync::Arc;

use lore::interface::LoreGlobalArgs;
use lore::storage::handle;
use lore::storage::mutable_list::LoreStorageMutableListArgs;
use lore::storage::mutable_list::LoreStorageMutableListItem;
use lore::storage::mutable_list::mutable_list;
use lore::storage::store::in_memory_for_tests;
use lore_base::error::SlowDown;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_storage::test_util::HookedStore;

use crate::call::test_support::recording_callback;
use crate::call::test_support::take_without_log_lines;
use crate::revision_graph::support::close_handle;
use crate::revision_graph::support::with_mutable_store;

/// An item whose listing gives up part way reports the pairs listed before it, then completes
/// with the listing's error rather than as a whole listing.
#[tokio::test]
async fn an_item_whose_listing_gives_up_completes_with_its_error() {
    let store = in_memory_for_tests("storage-mutable-list-gives-up").await;
    let partition = Partition::from([0x42; 16]);
    let key = Hash::from([1; 32]);
    store
        .mutable
        .clone()
        .store(partition, key, Hash::from([2; 32]), KeyType::BranchId)
        .await
        .expect("stores a pair to list");
    let giving_up = HookedStore::giving_up_listing(store.mutable.clone(), KeyType::BranchId);
    let handle = handle::register(Arc::new(with_mutable_store(&store, giving_up)));
    let (events, callback) = recording_callback();

    mutable_list(
        LoreGlobalArgs::default(),
        LoreStorageMutableListArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStorageMutableListItem {
                id: 7,
                partition,
                key_type: KeyType::BranchId,
            }]),
        },
        callback,
    )
    .await;
    close_handle(handle).await;

    let events = take_without_log_lines(&events);
    let entries = events
        .iter()
        .filter(|event| matches!(event, LoreEvent::StorageMutableListEntry(entry) if entry.id == 7))
        .count();
    let completions: Vec<i32> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::StorageMutableListItemComplete(complete) if complete.id == 7 => {
                Some(complete.error.error_code)
            }
            _ => None,
        })
        .collect();
    assert_eq!(entries, 1);
    assert_eq!(completions, [SlowDown.ffi_code()]);
}
