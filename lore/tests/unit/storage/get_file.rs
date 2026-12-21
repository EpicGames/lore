// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_get_file` and `lore_storage_get_file_resolved` keep the temporary file of a get
//! that fails, and resume from it.

use std::path::Path;

use lore::interface::LoreGlobalArgs;
use lore::storage::get_file_resolved::LoreStorageGetFileResolvedArgs;
use lore::storage::get_file_resolved::LoreStorageGetFileResolvedItem;
use lore::storage::get_file_resolved::get_file_resolved;
use lore::storage::handle;
use lore::storage::handle::LoreStore;
use lore::storage::store::StoreInternal;
use lore::storage::store::in_memory_for_tests;
use lore_base::test_util::TempDir;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// Gets the content `key` resolves to into `target` through `handle`, returning the call's status.
async fn get_resolved_into(handle: LoreStore, key: Hash, target: &Path) -> i32 {
    let status = get_file_resolved(
        LoreGlobalArgs::default(),
        LoreStorageGetFileResolvedArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStorageGetFileResolvedItem {
                id: 1,
                partition: partition(),
                key,
                context: context(),
                path: LoreString::from(target.to_string_lossy().as_ref()),
                ..Default::default()
            }]),
        },
        None,
    )
    .await;
    handle::unregister(handle);
    status
}

/// Maps `key` to the content at `address` in `bare`'s mutable store.
async fn map_key(bare: &StoreInternal, key: Hash, address: Address) {
    bare.mutable
        .clone()
        .store(partition(), key, address.hash, KeyType::Resolve)
        .await
        .expect("the key is mapped");
}

/// A get that fails keeps its temporary file, and a retry of it loads none of the leaves the failed
/// get wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_get_file_resumes_from_its_temporary_file() {
    const FAILING: usize = 8;

    let bare = in_memory_for_tests("get-file-resume").await;
    let target_dir = TempDir::new("lore-get-file-resume-");
    let target = target_dir.path().join("content.bin");
    let (content, leaves) = seeded_content(&[0; LEAVES]);
    let address = put_content(&bare, &content).await;

    let (failing, _) = hooked_handle(&bare, Some(leaves[FAILING]));
    assert_ne!(
        get_into(failing, address, &target).await,
        0,
        "the get fails"
    );
    assert!(
        target.with_extension("bin.loretmp").exists(),
        "the failed get keeps its temporary file"
    );

    let (resumed, loads) = hooked_handle(&bare, None);
    assert_eq!(
        get_into(resumed, address, &target).await,
        0,
        "the retry succeeds"
    );
    let loaded = leaves_loaded(&loads, &leaves);
    assert!(
        loaded.contains(&FAILING) && loaded.iter().all(|index| *index >= FAILING),
        "the retry loads the leaf the get failed at and none it wrote: {loaded:?}"
    );
    assert_eq!(std::fs::read(&target).expect("read the target"), content);
}

/// A resolved get that fails is resumed by a retry whose key still names the same content, and
/// not by one whose key has moved to other content, even content sharing leaves at the same
/// offsets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_get_file_resolved_resumes_only_for_the_content_it_wrote() {
    let last = LEAVES - 1;
    let mut moved_seeds = [0; LEAVES];
    moved_seeds[last] = 1;

    let bare = in_memory_for_tests("get-file-resolved-resume").await;
    let target_dir = TempDir::new("lore-get-file-resolved-resume-");
    let target = target_dir.path().join("content.bin");
    let key = lore_storage::hash_slice(b"the key a resolved get resumes for");
    let (content, leaves) = seeded_content(&[0; LEAVES]);
    let (moved_content, moved_leaves) = seeded_content(&moved_seeds);
    let address = put_content(&bare, &content).await;
    let moved = put_content(&bare, &moved_content).await;
    map_key(&bare, key, address).await;

    let (failing, _) = hooked_handle(&bare, Some(leaves[last]));
    assert_ne!(get_resolved_into(failing, key, &target).await, 0);
    let (resumed, loads) = hooked_handle(&bare, None);
    assert_eq!(get_resolved_into(resumed, key, &target).await, 0);
    assert_eq!(
        leaves_loaded(&loads, &leaves),
        [last],
        "the retry loads only the leaf the get failed at"
    );
    assert_eq!(std::fs::read(&target).expect("read the target"), content);

    std::fs::remove_file(&target).expect("remove the target");
    let (failing, _) = hooked_handle(&bare, Some(leaves[last]));
    assert_ne!(get_resolved_into(failing, key, &target).await, 0);
    map_key(&bare, key, moved).await;
    let (moved_get, loads) = hooked_handle(&bare, None);
    assert_eq!(get_resolved_into(moved_get, key, &target).await, 0);
    assert_eq!(
        leaves_loaded(&loads, &moved_leaves),
        (0..LEAVES).collect::<Vec<_>>(),
        "a get of the content the key moved to loads every leaf of it"
    );
    assert_eq!(
        std::fs::read(&target).expect("read the target"),
        moved_content
    );
}
