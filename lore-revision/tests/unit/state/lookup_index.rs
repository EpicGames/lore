// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::commit::merge_tree_changes;
use lore_revision::filter::FilterMode;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::*;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::diff3_collect;
use lore_revision::runtime::Cancellation;
use lore_revision::state::AttachOutcome;
use lore_revision::state::Detach;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_revision::state::diff_collect;
use lore_revision::state::lookup_index::test_util::MAX_BUILDS;
use lore_revision::state::lookup_index::test_util::MAX_DIRS;
use lore_revision::state::lookup_index::test_util::MAX_ENTRIES;
use lore_revision::state::lookup_index::test_util::MAX_TOO_WIDE;
use lore_revision::state::lookup_index::test_util::SEEN_SLOW_LEN;
use lore_revision::state::lookup_index::test_util::STEP_THRESHOLD;
use lore_revision::state::lookup_index::test_util::build_lookup_index_future_size_for_tests;
use lore_revision::state::lookup_index::test_util::build_lookup_index_with_cap_for_tests;
use lore_revision::state::lookup_index::test_util::hold_build_slot_for_tests;
use lore_revision::state::lookup_index::test_util::indexed_dir_count;
use lore_revision::state::lookup_index::test_util::indexed_entry_count;
use lore_revision::state::lookup_index::test_util::is_dir_indexed;
use lore_revision::state::lookup_index::test_util::is_dir_seen_slow;
use lore_revision::state::lookup_index::test_util::is_dir_too_wide;
use lore_revision::state::lookup_index::test_util::resolve_lookup_index_slow_future_size_for_tests;
use lore_revision::state::node_discard_free;
use lore_revision::state::node_discard_fused;
use lore_revision::state::node_discard_walk;
use lore_revision::state::step_counting;
use lore_storage::hash::hash_string;

use crate::helper::in_memory;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::revision_state;
use crate::helper::test_store_create;

async fn with_repo<F, Fut>(test: F)
where
    F: FnOnce(Arc<RepositoryContext>) -> Fut,
    Fut: Future<Output = ()>,
{
    let (immutable, mutable, execution) = test_store_create().await.expect("creating stores");
    LORE_CONTEXT
        .scope(execution, async move {
            test(in_memory::repository(immutable, mutable)).await;
        })
        .await;
}

/// Runs two slow misses on `dir` so it crosses the second-slow-scan gate and builds its index.
async fn trigger_index(state: &State, repository: &Arc<RepositoryContext>, dir: NodeID) {
    for _ in 0..2 {
        assert!(
            state
                .find_subnode(
                    repository.clone(),
                    dir,
                    hash_string("__trigger_absent__.txt")
                )
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn small_directories_stay_unindexed_and_wide_directories_index_on_second_slow_scan() {
    with_repo(|repository| async move {
        let state = State::new();
        let small = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("small"),
            "small",
        )
        .await;
        for i in 0..(STEP_THRESHOLD - 1) {
            let name = format!("s{i:03}.txt");
            add(&state, repository.clone(), small, file(&name), &name).await;
        }

        for _ in 0..5 {
            assert!(
                state
                    .find_subnode(repository.clone(), small, hash_string("missing.txt"))
                    .await
                    .is_err()
            );
        }
        assert!(!is_dir_indexed(&state, small));
        assert_eq!(indexed_dir_count(&state), 0);

        let wide = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("wide"),
            "wide",
        )
        .await;
        let width = STEP_THRESHOLD + 20;
        let mut first_id = INVALID_NODE;
        for i in 0..width {
            let name = format!("w{i:03}.txt");
            let id = add(&state, repository.clone(), wide, file(&name), &name).await;
            if i == 0 {
                first_id = id;
            }
        }

        // First slow scan records `wide` without building so one-off lookups never pay a full list.
        assert_eq!(
            state
                .find_subnode(repository.clone(), wide, hash_string("w000.txt"))
                .await
                .unwrap(),
            first_id
        );
        assert!(!is_dir_indexed(&state, wide));

        // Second slow scan builds the index.
        assert_eq!(
            state
                .find_subnode(repository.clone(), wide, hash_string("w000.txt"))
                .await
                .unwrap(),
            first_id
        );
        assert!(is_dir_indexed(&state, wide));
        assert_eq!(indexed_entry_count(&state), width as usize);

        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_chain_steps();
        for i in 0..width {
            let name = format!("w{i:03}.txt");
            assert!(
                state
                    .find_subnode(repository.clone(), wide, hash_string(&name))
                    .await
                    .is_ok()
            );
        }
        assert_eq!(step_counting::thread_chain_steps() - before, 0);
    })
    .await;
}

#[tokio::test]
async fn matches_deleted_and_duplicate_hash_semantics_without_eviction() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let filler = STEP_THRESHOLD + 8;
        for i in 0..filler {
            let name = format!("f{i:03}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        let target_hash = hash_string("dup.txt");
        let older = add(&state, repository.clone(), dir, file("dup.txt"), "dup.txt").await;
        let newer = add(&state, repository.clone(), dir, file("DUP.txt"), "DUP.txt").await;

        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            newer
        );
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (newer, false)
        );

        state
            .node_mark(
                &repository,
                newer,
                Mark::staged(NodeFlags::StagedDelete, true),
            )
            .await
            .unwrap();
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            newer
        );
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (older, false)
        );

        state
            .node_mark(&repository, older, Mark::DIRTY_DELETE)
            .await
            .unwrap();
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (older, false)
        );

        state
            .node_mark(
                &repository,
                older,
                Mark::staged(NodeFlags::StagedDelete, true),
            )
            .await
            .unwrap();
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (newer, true)
        );
        assert!(is_dir_indexed(&state, dir));

        // Prepending a third live variant updates the bucket in place so live preference picks it.
        let third = add(&state, repository.clone(), dir, file("Dup.txt"), "Dup.txt").await;
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (third, false)
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            third
        );
    })
    .await;
}

#[tokio::test]
async fn stays_consistent_across_prepends_moves_renames_detaches_discards_and_sweeps() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let other = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("other"),
            "other",
        )
        .await;
        let width = STEP_THRESHOLD + 10;
        let mut ids = Vec::new();
        for i in 0..width {
            let name = format!("f{i:03}.txt");
            ids.push(add(&state, repository.clone(), dir, file(&name), &name).await);
        }

        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        let added = add(
            &state,
            repository.clone(),
            dir,
            file("added.txt"),
            "added.txt",
        )
        .await;
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("added.txt"))
                .await
                .unwrap(),
            added
        );

        // Detaching without a sweep updates the index in place (head and non-head).
        assert!(
            state
                .node_detach(repository.clone(), added, Detach::Always)
                .await
                .unwrap()
        );
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("added.txt"))
                .await
                .is_err()
        );

        let middle = ids[5];
        assert!(
            state
                .node_detach(repository.clone(), middle, Detach::Always)
                .await
                .unwrap()
        );
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f005.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f004.txt"))
                .await
                .unwrap(),
            ids[4]
        );

        // Add again, then rename to a new hash: updates the index in place without eviction.
        let added2 = add(
            &state,
            repository.clone(),
            dir,
            file("added2.txt"),
            "added2.txt",
        )
        .await;
        assert!(is_dir_indexed(&state, dir));
        state
            .node_rename(
                repository.clone(),
                added2,
                NameChange::Rename("renamed.txt"),
            )
            .await
            .unwrap();
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("added2.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("renamed.txt"))
                .await
                .unwrap(),
            added2
        );
        assert!(is_dir_indexed(&state, dir));

        // Move out of `dir` into `other`: updates `dir` in place without eviction.
        state
            .node_move(
                repository.clone(),
                added2,
                other,
                NameChange::Keep,
                Mark::staged(NodeFlags::StagedMove, true),
            )
            .await
            .unwrap();
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("renamed.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), other, hash_string("renamed.txt"))
                .await
                .unwrap(),
            added2
        );

        // `node_discard_fused` on a file drops it from its parent's entry in place.
        let sibling_wide = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("sibling_wide"),
            "sibling_wide",
        )
        .await;
        for i in 0..(STEP_THRESHOLD + 8) {
            let name = format!("s{i:03}.txt");
            add(&state, repository.clone(), sibling_wide, file(&name), &name).await;
        }
        trigger_index(&state, &repository, sibling_wide).await;
        assert!(is_dir_indexed(&state, dir));
        assert!(is_dir_indexed(&state, sibling_wide));
        let entries_before_discard = indexed_entry_count(&state);
        let victim = ids[6];
        node_discard_fused(state.clone(), repository.clone(), victim)
            .await
            .unwrap();
        assert!(is_dir_indexed(&state, dir));
        assert!(is_dir_indexed(&state, sibling_wide));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f006.txt"))
                .await
                .is_err()
        );
        // The Detached patch logged by `detach_exclusive` was drained in place without evicting.
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(indexed_entry_count(&state), entries_before_discard - 1);

        // Discarding the current chain head logs a Detached patch and updates the entry in place.
        let head_victim = add(
            &state,
            repository.clone(),
            dir,
            file("head_victim.txt"),
            "head_victim.txt",
        )
        .await;
        assert!(is_dir_indexed(&state, dir));
        node_discard_fused(state.clone(), repository.clone(), head_victim)
            .await
            .unwrap();
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("head_victim.txt"))
                .await
                .is_err()
        );
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(indexed_entry_count(&state), entries_before_discard - 1);
        assert_eq!(
            state
                .find_subnode(
                    repository.clone(),
                    dir,
                    hash_string(&format!("f{:03}.txt", width - 1))
                )
                .await
                .unwrap(),
            ids[(width - 1) as usize]
        );
        let after_head = add(
            &state,
            repository.clone(),
            dir,
            file("after_head.txt"),
            "after_head.txt",
        )
        .await;
        assert!(is_dir_indexed(&state, dir));
        // Even if `after_head` reused `head_victim`'s freed slot, the old name stays absent.
        assert_eq!(after_head, head_victim);
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("head_victim.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("after_head.txt"))
                .await
                .unwrap(),
            after_head
        );

        // `node_sweep_detached` advances `reclaims` and clears the index.
        state.node_sweep_detached(&repository).await.unwrap();
        assert_eq!(indexed_dir_count(&state), 0);
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f007.txt"))
                .await
                .unwrap(),
            ids[7]
        );
    })
    .await;
}

#[tokio::test]
async fn discarding_subtree_via_fused_and_free_does_not_poison_reused_slot() {
    with_repo(|repository| async move {
        for use_free in [false, true] {
            let state = State::new();
            let outer = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("outer"),
                "outer",
            )
            .await;
            let big = add(&state, repository.clone(), outer, directory("big"), "big").await;
            let width = STEP_THRESHOLD + 8;
            for i in 0..width {
                let name = format!("old{i:03}.txt");
                add(&state, repository.clone(), big, file(&name), &name).await;
            }

            trigger_index(&state, &repository, big).await;
            assert!(is_dir_indexed(&state, big));

            // Discarding `outer` must not bump `State::reclaims` or evict unrelated indexed dirs,
            // while freeing `big` empties `big`'s chain log so probing a reused slot never returns
            // stale children from `big`.
            let sibling_wide = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("sibling_wide"),
                "sibling_wide",
            )
            .await;
            for i in 0..width {
                let name = format!("s{i:03}.txt");
                add(&state, repository.clone(), sibling_wide, file(&name), &name).await;
            }
            trigger_index(&state, &repository, sibling_wide).await;
            assert!(is_dir_indexed(&state, sibling_wide));

            let reclaims_before = state.reclaims();
            if use_free {
                let collected = Arc::new(parking_lot::Mutex::new(Vec::new()));
                let sink = collected.clone();
                node_discard_walk(state.clone(), repository.clone(), outer, move |id, _| {
                    sink.lock().push(id);
                })
                .await
                .unwrap();
                let below = std::mem::take(&mut *collected.lock());
                node_discard_free(&state, &repository, &[(outer, 0)], below, |_, _| {})
                    .await
                    .unwrap();
            } else {
                node_discard_fused(state.clone(), repository.clone(), outer)
                    .await
                    .unwrap();
            }
            assert_eq!(state.reclaims(), reclaims_before);
            assert!(is_dir_indexed(&state, sibling_wide));

            // Allocate fresh directories until `big`'s exact freed NodeID is reused so we verify
            // its stale index entry cannot poison the new directory at the same slot.
            let mut reused_big = None;
            for i in 0..80 {
                let dname = format!("fresh_{i:02}");
                let id = add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    directory(&dname),
                    &dname,
                )
                .await;
                if id == big {
                    reused_big = Some(id);
                    break;
                }
            }
            let fresh = reused_big.expect("big's freed slot should be reused");
            assert_eq!(fresh, big);
            let new_file = add(
                &state,
                repository.clone(),
                fresh,
                file("new.txt"),
                "new.txt",
            )
            .await;

            assert_eq!(
                state
                    .find_subnode(repository.clone(), fresh, hash_string("new.txt"))
                    .await
                    .unwrap(),
                new_file
            );
            assert!(
                state
                    .find_subnode(repository.clone(), fresh, hash_string("old000.txt"))
                    .await
                    .is_err()
            );
            assert!(
                state
                    .find_live_subnode(repository.clone(), fresh, hash_string("old000.txt"))
                    .await
                    .is_err()
            );
            assert!(!is_dir_indexed(&state, fresh));
        }
    })
    .await;
}

#[tokio::test]
async fn non_resident_candidate_block_resolves_through_slow_path() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        // Exceed BLOCK_NODE_COUNT (512) so children span a second node block.
        let width = 600u32;
        for i in 0..width {
            let name = format!("f{i:04}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        let rev = commit(&repository, &state, Hash::default(), branch_id()).await;

        let loaded = revision_state(&repository, rev).await;
        let dir_id = loaded
            .find_node_link(repository.clone(), "dir")
            .await
            .unwrap()
            .node;
        trigger_index(&loaded, &repository, dir_id).await;
        assert!(is_dir_indexed(&loaded, dir_id));

        loaded.evict_blocks_for_tests();
        assert!(is_dir_indexed(&loaded, dir_id));

        // Verify the candidate's block (block 1) is actually non-resident before probing.
        let target_id = state
            .find_subnode(repository.clone(), dir, hash_string("f0599.txt"))
            .await
            .unwrap();
        assert_ne!(NodeBlock::index(target_id), NodeBlock::index(dir_id));
        assert!(loaded.resident_block(NodeBlock::index(target_id)).is_none());

        step_counting::set_chain_step_counting(true);
        let steps_before = step_counting::thread_chain_steps();
        let indexed_live = loaded
            .find_live_subnode(repository.clone(), dir_id, hash_string("f0599.txt"))
            .await
            .unwrap();
        let indexed_plain = loaded
            .find_subnode(repository.clone(), dir_id, hash_string("f0599.txt"))
            .await
            .unwrap();
        // Resolved via the index's slow path without walking the chain.
        assert_eq!(step_counting::thread_chain_steps() - steps_before, 0);

        loaded.clear_lookup_index_for_tests();
        let walked_live = loaded
            .find_live_subnode(repository.clone(), dir_id, hash_string("f0599.txt"))
            .await
            .unwrap();
        let walked_plain = loaded
            .find_subnode(repository.clone(), dir_id, hash_string("f0599.txt"))
            .await
            .unwrap();
        assert_eq!(indexed_live, walked_live);
        assert_eq!(indexed_plain, walked_plain);
    })
    .await;
}

#[tokio::test]
async fn too_wide_directory_aborts_indexing_and_avoids_repeated_relists_across_writes() {
    with_repo(|repository| async move {
        let state = State::new();
        let cap = (STEP_THRESHOLD + 20) as usize;

        let wide = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("wide"),
            "wide",
        )
        .await;
        for i in 0..(cap + 10) {
            let name = format!("w{i:04}.txt");
            add(&state, repository.clone(), wide, file(&name), &name).await;
        }

        // Building with a cap smaller than `wide` aborts early and marks `wide` too wide.
        build_lookup_index_with_cap_for_tests(&state, repository.clone(), wide, cap).await;
        assert!(!is_dir_indexed(&state, wide));
        assert!(is_dir_too_wide(&state, wide));

        // Additional writes + finds must not trigger fresh full listings while in the same reclaim count.
        step_counting::set_chain_step_counting(true);
        let walks_before = step_counting::thread_walk_steps();
        for i in 0..5u32 {
            let name = format!("extra{i}.txt");
            add(&state, repository.clone(), wide, file(&name), &name).await;
            assert!(
                state
                    .find_subnode(repository.clone(), wide, hash_string("absent.txt"))
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            step_counting::thread_walk_steps() - walks_before,
            0,
            "too-wide directory should not be re-listed on subsequent finds after writes"
        );

        // Overflowing MAX_TOO_WIDE evicts the oldest `too_wide` marker cleanly.
        for d in 0..(MAX_TOO_WIDE + 4) {
            let dname = format!("tw{d:02}");
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(&dname),
                &dname,
            )
            .await;
            for i in 0..(cap + 2) {
                let fname = format!("f{i:03}.txt");
                add(&state, repository.clone(), dir, file(&fname), &fname).await;
            }
            build_lookup_index_with_cap_for_tests(&state, repository.clone(), dir, cap).await;
            assert!(is_dir_too_wide(&state, dir));
        }
        assert!(!is_dir_too_wide(&state, wide));
    })
    .await;
}

#[tokio::test]
async fn reattach_replacing_holder_updates_in_place_and_stays_consistent() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let other = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("other"),
            "other",
        )
        .await;
        let width = STEP_THRESHOLD + 12;
        let mut holder = INVALID_NODE;
        for i in 0..width {
            let name = format!("f{i:03}.txt");
            let id = add(&state, repository.clone(), dir, file(&name), &name).await;
            if i == 3 {
                holder = id;
            }
        }
        let mover = add(
            &state,
            repository.clone(),
            other,
            file("mover.txt"),
            "mover.txt",
        )
        .await;

        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        let outcome = state
            .node_reattach_replacing(repository.clone(), mover, dir, "f003.txt", holder)
            .await
            .unwrap();
        assert_eq!(outcome, AttachOutcome::Attached(mover));

        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f003.txt"))
                .await
                .unwrap(),
            mover
        );
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, hash_string("f003.txt"))
                .await
                .unwrap(),
            (mover, false)
        );
    })
    .await;
}

#[tokio::test]
async fn chain_log_overflow_and_rename_onto_occupied_bucket_evict_and_stay_consistent() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let width = STEP_THRESHOLD + 10;
        for i in 0..width {
            let name = format!("f{i:03}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        let target_hash = hash_string("dup.txt");
        let older = add(&state, repository.clone(), dir, file("dup.txt"), "dup.txt").await;
        state
            .node_mark(
                &repository,
                older,
                Mark::staged(NodeFlags::StagedDelete, true),
            )
            .await
            .unwrap();
        let mover = add(
            &state,
            repository.clone(),
            dir,
            file("mover.txt"),
            "mover.txt",
        )
        .await;
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        // Rename `mover.txt` onto `DUP.txt` (an occupied hash bucket): `catch_up` conservatively
        // marks the entry stale, evicts it, and falls back to exact chain order.
        state
            .node_rename(repository.clone(), mover, NameChange::Rename("DUP.txt"))
            .await
            .unwrap();
        assert_eq!(
            state
                .find_live_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            (mover, false)
        );
        // First lookup after the occupied-bucket rename evicted the stale entry.
        assert!(!is_dir_indexed(&state, dir));
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, target_hash)
                .await
                .unwrap(),
            mover
        );
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("mover.txt"))
                .await
                .is_err()
        );

        // Rebuild at the current log, then overflow the initial ChainLog ring (16 patches) without
        // probing in between: the next lookup detects log overflow, evicts, and returns exact data.
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));
        let mut last_added = INVALID_NODE;
        for i in 0..(CHAIN_LOG_INITIAL + 4) {
            let name = format!("burst_{i:03}.txt");
            last_added = add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        assert_eq!(
            state
                .find_subnode(
                    repository.clone(),
                    dir,
                    hash_string(&format!("burst_{:03}.txt", CHAIN_LOG_INITIAL + 3))
                )
                .await
                .unwrap(),
            last_added
        );
        // Log overflow evicted the entry on that probe (and finding the head took 1 step, so it
        // did not immediately rebuild).
        assert!(!is_dir_indexed(&state, dir));
        // The rebuild grew the ChainLog ring, so another burst of CHAIN_LOG_INITIAL + 4 stays
        // covered and indexed.
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));
        for i in 0..(CHAIN_LOG_INITIAL + 4) {
            let name = format!("burst2_{i:03}.txt");
            let id = add(&state, repository.clone(), dir, file(&name), &name).await;
            last_added = id;
        }
        assert_eq!(
            state
                .find_subnode(
                    repository.clone(),
                    dir,
                    hash_string(&format!("burst2_{:03}.txt", CHAIN_LOG_INITIAL + 3))
                )
                .await
                .unwrap(),
            last_added
        );
        assert!(is_dir_indexed(&state, dir));
    })
    .await;
}

#[tokio::test]
async fn pending_discard_and_free_pending_clears_lookup_index() {
    with_repo(|repository| async move {
        let state = State::new();
        let outer = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("outer"),
            "outer",
        )
        .await;
        let big = add(&state, repository.clone(), outer, directory("big"), "big").await;
        for i in 0..(STEP_THRESHOLD + 8) {
            let name = format!("p{i:03}.txt");
            add(&state, repository.clone(), big, file(&name), &name).await;
        }
        trigger_index(&state, &repository, big).await;
        assert!(is_dir_indexed(&state, big));

        let detached = state
            .node_discard_pending(
                repository.clone(),
                outer,
                ROOT_NODE,
                hash_string("outer"),
                &mut Vec::new(),
            )
            .await
            .unwrap();
        assert!(detached.is_some());

        state.node_free_pending(&repository).await.unwrap();
        assert_eq!(indexed_dir_count(&state), 0);

        let fresh = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("fresh"),
            "fresh",
        )
        .await;
        assert!(
            state
                .find_subnode(repository.clone(), fresh, hash_string("p000.txt"))
                .await
                .is_err()
        );
    })
    .await;
}

#[tokio::test]
async fn differential_index_matches_unindexed_walk_under_mixed_mutations() {
    with_repo(|repository| async move {
        let state = State::new();
        let d1 = add(&state, repository.clone(), ROOT_NODE, directory("d1"), "d1").await;
        let d2 = add(&state, repository.clone(), ROOT_NODE, directory("d2"), "d2").await;
        let dirs = [d1, d2];

        let mut live_nodes: Vec<(NodeID, NodeID, String)> = Vec::new();
        for (di, &dir) in dirs.iter().enumerate() {
            for i in 0..(STEP_THRESHOLD + 20) {
                let name = format!("init_{di}_{i:03}.txt");
                let id = add(&state, repository.clone(), dir, file(&name), &name).await;
                live_nodes.push((dir, id, name));
            }
            trigger_index(&state, &repository, dir).await;
        }

        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut probe_names: Vec<String> = live_nodes.iter().map(|(_, _, n)| n.clone()).collect();
        for step in 0..120u32 {
            let op = next_u64() % 7;
            let dir = dirs[(next_u64() as usize) % dirs.len()];
            match op {
                0 => {
                    let name = format!("gen_{step:03}.txt");
                    let id = add(&state, repository.clone(), dir, file(&name), &name).await;
                    live_nodes.push((dir, id, name.clone()));
                    probe_names.push(name);
                }
                1 if !live_nodes.is_empty() => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let (parent, _, ref name) = live_nodes[idx];
                    let upper = name.to_uppercase();
                    let id = add(&state, repository.clone(), parent, file(&upper), &upper).await;
                    live_nodes.push((parent, id, upper));
                }
                2 if !live_nodes.is_empty() => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let (_, id, _) = live_nodes[idx];
                    let mark = if next_u64().is_multiple_of(2) {
                        Mark::staged(NodeFlags::StagedDelete, true)
                    } else {
                        Mark::DIRTY_DELETE
                    };
                    state.node_mark(&repository, id, mark).await.unwrap();
                }
                3 if live_nodes.len() > 10 => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let (_, id, _) = live_nodes.swap_remove(idx);
                    let _ = state
                        .node_detach(repository.clone(), id, Detach::Always)
                        .await
                        .unwrap();
                }
                4 if !live_nodes.is_empty() => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let new_name = format!("ren_{step:03}.txt");
                    let (_, id, ref mut name) = live_nodes[idx];
                    state
                        .node_rename(repository.clone(), id, NameChange::Rename(&new_name))
                        .await
                        .unwrap();
                    *name = new_name.clone();
                    probe_names.push(new_name);
                }
                5 if !live_nodes.is_empty() => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let (ref mut parent, id, _) = live_nodes[idx];
                    let target = if *parent == d1 { d2 } else { d1 };
                    state
                        .node_move(
                            repository.clone(),
                            id,
                            target,
                            NameChange::Keep,
                            Mark::staged(NodeFlags::StagedMove, true),
                        )
                        .await
                        .unwrap();
                    *parent = target;
                }
                _ if live_nodes.len() > 10 => {
                    let idx = (next_u64() as usize) % live_nodes.len();
                    let (_, id, _) = live_nodes.swap_remove(idx);
                    node_discard_fused(state.clone(), repository.clone(), id)
                        .await
                        .unwrap();
                }
                _ => {}
            }

            if step % 15 == 14 {
                for &check_dir in &dirs {
                    assert!(
                        is_dir_indexed(&state, check_dir),
                        "dir {check_dir} should stay indexed across mutations at step {step}"
                    );
                    let mut indexed_answers = Vec::with_capacity(probe_names.len());
                    for name in &probe_names {
                        let h = hash_string(name);
                        let plain = state
                            .find_subnode(repository.clone(), check_dir, h)
                            .await
                            .ok();
                        let live = state
                            .find_live_subnode_if_present(repository.clone(), check_dir, h)
                            .await
                            .unwrap();
                        indexed_answers.push((plain, live));
                    }
                    // Compare against a raw chain walk without clearing the index, so every
                    // subsequent batch of mutations continues exercising the indexed directories.
                    let children = state
                        .node_children_with_node(repository.clone(), check_dir)
                        .await
                        .unwrap();
                    for (name, (got_plain, got_live)) in probe_names.iter().zip(indexed_answers) {
                        let h = hash_string(name);
                        let exp_plain = children
                            .iter()
                            .find(|(_, node)| node.name_hash == h)
                            .map(|&(id, _)| id);
                        let mut exp_live = None;
                        let mut exp_deleted: Option<(NodeID, bool)> = None;
                        for &(id, ref node) in &children {
                            if node.name_hash != h {
                                continue;
                            }
                            if !node.is_deleted() {
                                exp_live = Some((id, false));
                                break;
                            }
                            let sd = node.is_staged_delete();
                            if exp_deleted.is_none()
                                || matches!(exp_deleted, Some((_, true))) && !sd
                            {
                                exp_deleted = Some((id, sd));
                            }
                        }
                        let exp_live = exp_live.or(exp_deleted);
                        assert_eq!(
                            got_plain, exp_plain,
                            "plain mismatch for {name} at step {step}"
                        );
                        assert_eq!(
                            got_live, exp_live,
                            "live mismatch for {name} at step {step}"
                        );
                    }
                    if !is_dir_indexed(&state, check_dir) {
                        trigger_index(&state, &repository, check_dir).await;
                    }
                }
            }
        }
    })
    .await;
}

#[tokio::test]
async fn deep_ancestors_never_evict_wide_directory_and_lru_respects_caps() {
    with_repo(|repository| async move {
        let state = State::new();
        let mut parent = ROOT_NODE;
        for depth in 0..12 {
            let name = format!("l{depth:02}");
            parent = add(&state, repository.clone(), parent, directory(&name), &name).await;
        }
        let width = STEP_THRESHOLD + 128;
        for i in 0..width {
            let dname = format!("d{i:04}");
            let d = add(
                &state,
                repository.clone(),
                parent,
                directory(&dname),
                &dname,
            )
            .await;
            add(&state, repository.clone(), d, file("f.txt"), "f.txt").await;
        }

        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_chain_steps();
        for i in 0..width {
            let path = format!("l00/l01/l02/l03/l04/l05/l06/l07/l08/l09/l10/l11/d{i:04}/f.txt");
            assert!(
                state
                    .locate_node(repository.clone(), &path)
                    .await
                    .unwrap()
                    .is_valid()
            );
        }
        let steps = step_counting::thread_chain_steps() - before;

        assert!(is_dir_indexed(&state, parent));
        assert_eq!(indexed_dir_count(&state), 1);
        assert!(
            steps <= u64::from(width) * 18,
            "deep wide-dir lookup took {steps} steps for {width} sibling dirs"
        );

        for d in 0..(MAX_DIRS + 6) {
            let dname = format!("wide_{d:02}");
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(&dname),
                &dname,
            )
            .await;
            for i in 0..(STEP_THRESHOLD + 4) {
                let fname = format!("x{i:03}.txt");
                add(&state, repository.clone(), dir, file(&fname), &fname).await;
            }
            trigger_index(&state, &repository, dir).await;
        }
        assert!(indexed_dir_count(&state) <= MAX_DIRS);
        assert!(indexed_entry_count(&state) <= MAX_ENTRIES);
    })
    .await;
}

#[tokio::test]
async fn served_state_clears_and_bypasses_lookup_index() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        for i in 0..(STEP_THRESHOLD + 10) {
            let name = format!("f{i:03}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        state.mark_served();
        assert_eq!(indexed_dir_count(&state), 0);
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("missing.txt"))
                .await
                .is_err()
        );
        assert_eq!(indexed_dir_count(&state), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_publishes_moves_and_probes_stay_consistent() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let sink = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("sink"),
            "sink",
        )
        .await;
        let initial = STEP_THRESHOLD + 64;
        for i in 0..initial {
            let name = format!("init{i:04}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        // Keep one name permanently held by alternating between two nodes while readers probe.
        let swap_hash = hash_string("swapped.txt");
        let first_swap = add(
            &state,
            repository.clone(),
            dir,
            file("swapped.txt"),
            "swapped.txt",
        )
        .await;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut tasks = tokio::task::JoinSet::new();
        // Mover task: replaces `swapped.txt` in `dir` repeatedly without ever leaving it absent.
        {
            let state = state.clone();
            let repo = repository.clone();
            let stop = stop.clone();
            lore_base::lore_spawn!(tasks, async move {
                let mut current = first_swap;
                for round in 0..80u32 {
                    let name = format!("stage_{round}.txt");
                    let next = state
                        .node_add(repo.clone(), sink, file(&name), &name)
                        .await
                        .unwrap();
                    let outcome = state
                        .node_reattach_replacing(repo.clone(), next, dir, "swapped.txt", current)
                        .await
                        .unwrap();
                    assert_eq!(outcome, AttachOutcome::Attached(next));
                    current = next;
                }
                stop.store(true, std::sync::atomic::Ordering::Release);
            });
        }
        // Reader + writer tasks probing `swapped.txt` and adding distinct siblings concurrently.
        for t in 0..3u32 {
            let state = state.clone();
            let repo = repository.clone();
            let stop = stop.clone();
            lore_base::lore_spawn!(tasks, async move {
                let mut j = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Acquire) || j < 60 {
                    let found_plain = state
                        .find_subnode(repo.clone(), dir, swap_hash)
                        .await
                        .expect("swapped.txt must always be found during replacing reattach");
                    let found_live = state
                        .find_live_subnode(repo.clone(), dir, swap_hash)
                        .await
                        .expect("swapped.txt must always be live during replacing reattach");
                    assert!(!found_live.1);
                    assert!(found_plain.is_valid_node_id());
                    if j < 60 {
                        let name = format!("t{t}_{j:03}.txt");
                        let id = state
                            .node_add(repo.clone(), dir, file(&name), &name)
                            .await
                            .unwrap();
                        assert_eq!(
                            state
                                .find_subnode(repo.clone(), dir, hash_string(&name))
                                .await
                                .unwrap(),
                            id
                        );
                    }
                    j += 1;
                }
            });
        }
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }

        for t in 0..3u32 {
            for j in 0..60u32 {
                let name = format!("t{t}_{j:03}.txt");
                assert!(
                    state
                        .find_subnode(repository.clone(), dir, hash_string(&name))
                        .await
                        .is_ok()
                );
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_publishes_and_detaches_stay_consistent() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let initial = STEP_THRESHOLD + 64;
        for i in 0..initial {
            let name = format!("init{i:04}.txt");
            add(&state, repository.clone(), dir, file(&name), &name).await;
        }
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        let mut tasks = tokio::task::JoinSet::new();
        for t in 0..4u32 {
            let state = state.clone();
            let repo = repository.clone();
            lore_base::lore_spawn!(tasks, async move {
                for j in 0..80u32 {
                    let name = format!("w{t}_{j:03}.txt");
                    let id = state
                        .node_add(repo.clone(), dir, file(&name), &name)
                        .await
                        .unwrap();
                    assert_eq!(
                        state
                            .find_subnode(repo.clone(), dir, hash_string(&name))
                            .await
                            .unwrap(),
                        id
                    );
                    if j % 3 == 0 {
                        assert!(
                            state
                                .node_detach(repo.clone(), id, Detach::Always)
                                .await
                                .unwrap()
                        );
                        assert!(
                            state
                                .find_subnode(repo.clone(), dir, hash_string(&name))
                                .await
                                .is_err()
                        );
                    }
                    let init_name = format!("init{:04}.txt", (j + t * 13) % initial);
                    assert!(
                        state
                            .find_live_subnode(repo.clone(), dir, hash_string(&init_name))
                            .await
                            .is_ok()
                    );
                }
            });
        }
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }
        // Final probe re-establishes or uses the index cleanly and matches every survivor.
        for t in 0..4u32 {
            for j in 0..80u32 {
                let name = format!("w{t}_{j:03}.txt");
                let found = state
                    .find_subnode(repository.clone(), dir, hash_string(&name))
                    .await
                    .is_ok();
                assert_eq!(found, j % 3 != 0);
            }
        }
        assert!(is_dir_indexed(&state, dir));
    })
    .await;
}

#[tokio::test]
async fn merging_deep_wide_dirs_and_bulk_dir_deletes_takes_linear_steps() {
    with_repo(|repository| async move {
        let branch = branch_id();
        let count = 600u32;

        let base_state = State::new();
        add(
            &base_state,
            repository.clone(),
            ROOT_NODE,
            file("anchor.txt"),
            "anchor.txt",
        )
        .await;
        let base_rev = commit(&repository, &base_state, Hash::default(), branch).await;

        let target_state = revision_state(&repository, base_rev).await;
        let anchor = target_state
            .find_node_link(repository.clone(), "anchor.txt")
            .await
            .unwrap()
            .node;
        target_state
            .node_modify_staged(
                &repository,
                anchor,
                &lore_revision::state::Content {
                    mode: 0o644,
                    size: 2,
                    address: Address::zero_context_hash(Hash::from_u64(2)),
                },
            )
            .await
            .unwrap();
        let target_rev = commit(&repository, &target_state, base_rev, branch_id()).await;

        let source_state = revision_state(&repository, base_rev).await;
        let mut parent = ROOT_NODE;
        for lvl in 0..10 {
            let name = format!("l{lvl}");
            parent = add(
                &source_state,
                repository.clone(),
                parent,
                directory(&name),
                &name,
            )
            .await;
        }
        for i in 0..count {
            let dname = format!("d{i:04}");
            let d = add(
                &source_state,
                repository.clone(),
                parent,
                directory(&dname),
                &dname,
            )
            .await;
            let mut f = file("f.txt");
            f.address = Address {
                hash: Hash::from_u64(1),
                context: Context::from(uuid::Uuid::from_u64_pair(1, u64::from(i) + 1)),
            };
            f.size = 1;
            add(&source_state, repository.clone(), d, f, "f.txt").await;
        }
        let source_rev = commit(&repository, &source_state, base_rev, branch_id()).await;

        let mut diff = diff3_collect(
            repository.clone(),
            base_rev,
            source_rev,
            target_rev,
            None,
            false,
        )
        .await
        .expect("diff3");
        let merged = revision_state(&repository, target_rev).await;
        let source_loaded = revision_state(&repository, source_rev).await;
        // Left on for the process: turning counting off would cut concurrent step tests short.
        step_counting::set_chain_step_counting(true);
        let f0 = step_counting::thread_chain_steps();
        let w0 = step_counting::thread_walk_steps();
        merge_tree_changes(
            repository.clone(),
            merged.clone(),
            &source_loaded,
            &mut diff.changes,
        )
        .await
        .expect("merge add");
        let add_finds = step_counting::thread_chain_steps() - f0;
        let add_walks = step_counting::thread_walk_steps() - w0;
        let merged_rev = merged
            .serialize(repository.clone(), &in_memory::token())
            .await
            .expect("serialize");

        assert!(
            add_finds < u64::from(count) * 150,
            "deep wide-dir add merge took {add_finds} find steps"
        );
        assert!(
            add_walks < u64::from(count) * 20,
            "deep wide-dir add merge took {add_walks} walk steps"
        );

        let del_state = revision_state(&repository, merged_rev).await;
        let deep_dir = del_state
            .find_node_link(repository.clone(), "l0/l1/l2/l3/l4/l5/l6/l7/l8/l9")
            .await
            .unwrap()
            .node;
        for child in del_state
            .node_children(repository.clone(), deep_dir)
            .await
            .unwrap()
        {
            del_state
                .node_delete(repository.clone(), child)
                .await
                .unwrap();
        }
        let del_rev = commit(&repository, &del_state, merged_rev, branch_id()).await;

        let s_before = revision_state(&repository, merged_rev).await;
        let s_del = revision_state(&repository, del_rev).await;
        let mut del_changes = diff_collect(
            repository.clone(),
            s_before,
            repository.clone(),
            s_del.clone(),
            None,
            FilterMode::empty(),
        )
        .await
        .expect("diff delete");

        let merged_del = revision_state(&repository, merged_rev).await;
        let f1 = step_counting::thread_chain_steps();
        let w1 = step_counting::thread_walk_steps();
        merge_tree_changes(
            repository.clone(),
            merged_del.clone(),
            &s_del,
            &mut del_changes,
        )
        .await
        .expect("merge delete");
        let del_finds = step_counting::thread_chain_steps() - f1;
        let del_walks = step_counting::thread_walk_steps() - w1;

        assert!(
            del_finds < u64::from(count) * 100,
            "deep wide-dir delete merge took {del_finds} find steps"
        );
        assert!(
            del_walks < u64::from(count) * 15,
            "deep wide-dir delete merge took {del_walks} walk steps"
        );
        assert!(
            merged_del
                .node_children(repository.clone(), deep_dir)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn build_lookup_index_honors_cancellation_and_allows_retry() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let width = 320u32;
        let mut first_id = INVALID_NODE;
        for i in 0..width {
            let name = format!("c{i:04}.txt");
            let id = add(&state, repository.clone(), dir, file(&name), &name).await;
            if i == 0 {
                first_id = id;
            }
        }

        // First slow scan records `dir` in `seen_slow`; the second would build the index.
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("absent_1.txt"))
                .await
                .is_err()
        );
        assert!(!is_dir_indexed(&state, dir));

        step_counting::set_chain_step_counting(true);
        let walks_before = step_counting::thread_walk_steps();
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let cancelled = Arc::new(
            ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
                .with_cancellation(cancellation),
        );
        let found = LORE_CONTEXT
            .scope(
                cancelled,
                state.find_subnode(repository.clone(), dir, hash_string("c0000.txt")),
            )
            .await
            .expect("a cancelled index build still returns the already-found node");
        assert_eq!(found, first_id);
        assert_eq!(
            step_counting::thread_walk_steps() - walks_before,
            0,
            "a cancelled index build stops before listing children"
        );
        assert!(!is_dir_indexed(&state, dir));
        assert!(!is_dir_too_wide(&state, dir));

        // After the cancelled attempt, an uncancelled lookup succeeds and builds the index.
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("c0000.txt"))
                .await
                .unwrap(),
            first_id
        );
        assert!(is_dir_indexed(&state, dir));

        // Mid-walk cancellation: commit a directory spanning 4 node blocks (1,600 children), hold
        // block 3 behind a `HoldingStore` so the walk suspends mid-listing, cancel, then release
        // block 3 and assert the in-walk check stops well before visiting all 1,600 children.
        let wide = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("wide_cancel"),
            "wide_cancel",
        )
        .await;
        let mid_width = 1600u32;
        for i in 0..mid_width {
            let name = format!("m{i:04}.txt");
            add(&state, repository.clone(), wide, file(&name), &name).await;
        }
        let rev = commit(&repository, &state, Hash::default(), branch_id()).await;
        let (holding, held_repo) = super::holding_repository(&repository).await;
        let loaded = revision_state(&held_repo, rev).await;
        let wide_id = loaded
            .find_node_link(held_repo.clone(), "wide_cancel")
            .await
            .unwrap()
            .node;
        // Prepend order means the chain starts in the highest block (block 3) and walks downward;
        // holding block 2 suspends the walk after block 3 (~100-400 children), before blocks 1..0.
        let _ = loaded.block(held_repo.clone(), 2).await.unwrap();
        let block2_hash = loaded.block_hash_for_tests(2).expect("block 2 hash");
        loaded.evict_blocks_for_tests();
        holding.hold(block2_hash);

        let mid_cancel = Cancellation::new();
        let cancel_trigger = mid_cancel.clone();
        let mid_ctx = Arc::new(
            ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
                .with_cancellation(mid_cancel),
        );
        let build_state = loaded.clone();
        let build_repo = held_repo.clone();
        let gets_before = holding.gets();
        // Spawn on the current single-threaded test runtime (`tokio::task::spawn` via
        // `lore_spawn!` would run on the shared multi-threaded runtime, forcing a process-wide
        // `total_walk_steps()` read that parallel tests in the same binary can inflate).
        let build_fut = LORE_CONTEXT.scope(mid_ctx, async move {
            build_lookup_index_with_cap_for_tests(&build_state, build_repo, wide_id, MAX_ENTRIES)
                .await;
        });
        let walks_before_mid = step_counting::thread_walk_steps();
        let cancel_driver = async {
            // `build_lookup_index` loads block 0 (parent), block 3 (head), then suspends on block 2.
            while holding.gets() < gets_before + 3 {
                tokio::task::yield_now().await;
            }
            cancel_trigger.cancel();
            holding.release();
        };
        tokio::join!(build_fut, cancel_driver);
        let mid_walks = step_counting::thread_walk_steps() - walks_before_mid;
        assert!(
            mid_walks < u64::from(mid_width),
            "mid-walk cancellation should stop before walking all {mid_width} children \
             (walked {mid_walks})"
        );
        // Must have stopped before loading blocks 1 and 0 (only blocks 0, 3, 2 were fetched).
        assert_eq!(holding.gets() - gets_before, 3);
        assert!(!is_dir_indexed(&loaded, wide_id));
        assert!(!is_dir_too_wide(&loaded, wide_id));
    })
    .await;
}

#[tokio::test]
async fn wide_renames_moves_and_replacing_reattaches_stay_indexed_without_relisting() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let other = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("other"),
            "other",
        )
        .await;
        let width = 200u32;
        let mut ids = Vec::new();
        for i in 0..width {
            let name = format!("f{i:04}.txt");
            ids.push(add(&state, repository.clone(), dir, file(&name), &name).await);
        }
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));

        step_counting::set_chain_step_counting(true);
        let walks_before = step_counting::thread_walk_steps();
        let finds_before = step_counting::thread_chain_steps();

        // 50 renames in `dir` + lookups of old & new names: zero chain walks or re-lists.
        for (i, &id) in ids.iter().take(50).enumerate() {
            let new_name = format!("r{i:04}.txt");
            state
                .node_rename(repository.clone(), id, NameChange::Rename(&new_name))
                .await
                .unwrap();
            assert!(is_dir_indexed(&state, dir));
            assert!(
                state
                    .find_subnode(
                        repository.clone(),
                        dir,
                        hash_string(&format!("f{i:04}.txt"))
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                state
                    .find_subnode(repository.clone(), dir, hash_string(&new_name))
                    .await
                    .unwrap(),
                id
            );
        }

        // 50 moves out of `dir` into `other` + lookups: zero re-lists.
        for (i, &id) in ids.iter().skip(50).take(50).enumerate() {
            let orig = format!("f{:04}.txt", i + 50);
            state
                .node_move(
                    repository.clone(),
                    id,
                    other,
                    NameChange::Keep,
                    Mark::staged(NodeFlags::StagedMove, true),
                )
                .await
                .unwrap();
            assert!(is_dir_indexed(&state, dir));
            assert!(
                state
                    .find_subnode(repository.clone(), dir, hash_string(&orig))
                    .await
                    .is_err()
            );
        }

        // 30 replacing reattaches from `other` back over existing holders in `dir`: zero re-lists.
        for i in 0..30usize {
            let mover = ids[50 + i];
            let holder = ids[100 + i];
            let target_name = format!("f{:04}.txt", 100 + i);
            let outcome = state
                .node_reattach_replacing(repository.clone(), mover, dir, &target_name, holder)
                .await
                .unwrap();
            assert_eq!(outcome, AttachOutcome::Attached(mover));
            assert!(is_dir_indexed(&state, dir));
            assert_eq!(
                state
                    .find_subnode(repository.clone(), dir, hash_string(&target_name))
                    .await
                    .unwrap(),
                mover
            );
        }

        // Same-parent reattach without a holder and with a replaced holder: both stay indexed.
        let same_mover = ids[150];
        let outcome = state
            .node_reattach(repository.clone(), same_mover, dir, "same_fresh.txt")
            .await
            .unwrap();
        assert_eq!(outcome, AttachOutcome::Attached(same_mover));
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f0150.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("same_fresh.txt"))
                .await
                .unwrap(),
            same_mover
        );

        let same_holder = ids[151];
        let outcome = state
            .node_reattach_replacing(
                repository.clone(),
                same_mover,
                dir,
                "f0151.txt",
                same_holder,
            )
            .await
            .unwrap();
        assert_eq!(outcome, AttachOutcome::Attached(same_mover));
        assert!(is_dir_indexed(&state, dir));
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("same_fresh.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f0151.txt"))
                .await
                .unwrap(),
            same_mover
        );

        assert_eq!(
            step_counting::thread_walk_steps() - walks_before,
            0,
            "renames, moves out, and replacing reattaches should not re-list the directory"
        );
        assert_eq!(
            step_counting::thread_chain_steps() - finds_before,
            0,
            "lookups after renames, moves out, and replacing reattaches should hit the index"
        );
    })
    .await;
}

#[tokio::test]
async fn build_at_entry_cap_evicts_lru_other_dir_and_seen_slow_ring_wraps() {
    with_repo(|repository| async move {
        let state = State::new();
        let cold = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("cold"),
            "cold",
        )
        .await;
        let hot = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("hot"),
            "hot",
        )
        .await;
        let width = STEP_THRESHOLD + 8;
        for i in 0..width {
            let name = format!("c{i:03}.txt");
            add(&state, repository.clone(), cold, file(&name), &name).await;
            let name = format!("h{i:03}.txt");
            add(&state, repository.clone(), hot, file(&name), &name).await;
        }
        let cap = (width as usize) * 2 - 4;
        build_lookup_index_with_cap_for_tests(&state, repository.clone(), cold, cap).await;
        assert!(is_dir_indexed(&state, cold));
        build_lookup_index_with_cap_for_tests(&state, repository.clone(), hot, cap).await;
        // Fitting `hot` under `cap` evicts `cold` (LRU) rather than exceeding `cap`.
        assert!(!is_dir_indexed(&state, cold));
        assert!(is_dir_indexed(&state, hot));
        assert_eq!(indexed_entry_count(&state), width as usize);

        // Seen-slow ring past SEEN_SLOW_LEN wraps cleanly without indexing one-off slow scans.
        let mut ring_dirs = Vec::new();
        for d in 0..(SEEN_SLOW_LEN + 4) {
            let name = format!("ring_{d:02}");
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(&name),
                &name,
            )
            .await;
            for i in 0..width {
                let fname = format!("r{i:03}.txt");
                add(&state, repository.clone(), dir, file(&fname), &fname).await;
            }
            assert!(
                state
                    .find_subnode(repository.clone(), dir, hash_string("absent.txt"))
                    .await
                    .is_err()
            );
            assert!(!is_dir_indexed(&state, dir));
            ring_dirs.push(dir);
        }
        // The oldest ring entry was overwritten, so one more slow scan re-records it without
        // indexing, and a second scan indexes it.
        assert!(
            state
                .find_subnode(repository.clone(), ring_dirs[0], hash_string("absent.txt"))
                .await
                .is_err()
        );
        assert!(!is_dir_indexed(&state, ring_dirs[0]));
        assert!(
            state
                .find_subnode(repository.clone(), ring_dirs[0], hash_string("absent.txt"))
                .await
                .is_err()
        );
        assert!(is_dir_indexed(&state, ring_dirs[0]));
    })
    .await;
}

#[tokio::test]
async fn find_future_stays_smaller_than_boxed_cold_paths() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let find_fut = state.find_live_subnode(repository.clone(), dir, hash_string("victim.txt"));
        let find_size = std::mem::size_of_val(&find_fut);
        let build_size = build_lookup_index_future_size_for_tests(&state, repository.clone(), dir);
        let slow_size = resolve_lookup_index_slow_future_size_for_tests(
            &state,
            repository.clone(),
            dir,
            hash_string("victim.txt"),
        );
        assert!(
            find_size < build_size && find_size < slow_size,
            "find_live_subnode future ({find_size} B) must keep cold index futures boxed \
             (build={build_size} B, slow={slow_size} B)"
        );
    })
    .await;
}

#[tokio::test]
async fn concurrent_build_cap_and_rejected_build_backoff() {
    with_repo(|repository| async move {
        let state = State::new();
        let mut dirs = Vec::new();
        for d in 0..(MAX_BUILDS + 2) {
            let name = format!("bdir_{d:02}");
            let dir = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory(&name),
                &name,
            )
            .await;
            for i in 0..(STEP_THRESHOLD + 4) {
                let fname = format!("f{i:03}.txt");
                add(&state, repository.clone(), dir, file(&fname), &fname).await;
            }
            dirs.push(dir);
        }

        // Fill all `MAX_BUILDS` slots with guards, then verify an extra directory cannot start a
        // build until a slot is released.
        let mut guards = Vec::new();
        for &dir in dirs.iter().take(MAX_BUILDS) {
            guards.push(
                hold_build_slot_for_tests(&state, dir).expect("build slot within MAX_BUILDS"),
            );
        }
        assert!(hold_build_slot_for_tests(&state, dirs[MAX_BUILDS]).is_none());
        let overflow_dir = dirs[MAX_BUILDS + 1];
        for _ in 0..3 {
            assert!(
                state
                    .find_subnode(repository.clone(), overflow_dir, hash_string("absent.txt"))
                    .await
                    .is_err()
            );
        }
        assert!(!is_dir_indexed(&state, overflow_dir));

        guards.pop();
        trigger_index(&state, &repository, overflow_dir).await;
        assert!(is_dir_indexed(&state, overflow_dir));
        drop(guards);

        // Build rejection mid-walk clears `seen_slow` so the next slow scan backs off instead of
        // immediately re-listing. Use 1,200 children across 3 blocks (0, 1, 2) and hold middle
        // block 1 so `add` (which only touches parent block 0 and tail block 2) does not block.
        let racing_state = State::new();
        let racing = add(
            &racing_state,
            repository.clone(),
            ROOT_NODE,
            directory("racing"),
            "racing",
        )
        .await;
        for i in 0..1200u32 {
            let name = format!("r{i:04}.txt");
            add(
                &racing_state,
                repository.clone(),
                racing,
                file(&name),
                &name,
            )
            .await;
        }
        let rev = commit(&repository, &racing_state, Hash::default(), branch_id()).await;
        let (holding, held_repo) = super::holding_repository(&repository).await;
        let loaded = revision_state(&held_repo, rev).await;
        let racing_id = loaded
            .find_node_link(held_repo.clone(), "racing")
            .await
            .unwrap()
            .node;
        // Record `racing_id` in `seen_slow` with one slow scan.
        assert!(
            loaded
                .find_subnode(held_repo.clone(), racing_id, hash_string("absent.txt"))
                .await
                .is_err()
        );
        assert!(is_dir_seen_slow(&loaded, racing_id));

        let _ = loaded.block(held_repo.clone(), 1).await.unwrap();
        let block1_hash = loaded.block_hash_for_tests(1).expect("block 1 hash");
        loaded.evict_blocks_for_tests();
        holding.hold(block1_hash);

        let build_state = loaded.clone();
        let build_repo = held_repo.clone();
        let gets_before = holding.gets();
        let build_task = lore_base::lore_spawn!(async move {
            build_lookup_index_with_cap_for_tests(&build_state, build_repo, racing_id, MAX_ENTRIES)
                .await;
        });
        // `build_lookup_index` loads block 0 (parent), block 2 (head), then suspends on block 1.
        while holding.gets() < gets_before + 3 {
            tokio::task::yield_now().await;
        }
        // Mutate `racing_id` while the build is suspended on block 1, then release block 1.
        add(
            &loaded,
            held_repo.clone(),
            racing_id,
            file("concurrent_add.txt"),
            "concurrent_add.txt",
        )
        .await;
        holding.release();
        build_task.await.unwrap();

        assert!(!is_dir_indexed(&loaded, racing_id));
        assert!(
            !is_dir_seen_slow(&loaded, racing_id),
            "rejected build must clear seen_slow to back off"
        );
        // Next slow scan re-records `seen_slow` without indexing yet; the one after indexes it.
        assert!(
            loaded
                .find_subnode(held_repo.clone(), racing_id, hash_string("absent.txt"))
                .await
                .is_err()
        );
        assert!(!is_dir_indexed(&loaded, racing_id));
        assert!(is_dir_seen_slow(&loaded, racing_id));
        assert!(
            loaded
                .find_subnode(held_repo.clone(), racing_id, hash_string("absent.txt"))
                .await
                .is_err()
        );
        assert!(is_dir_indexed(&loaded, racing_id));
    })
    .await;
}

#[tokio::test]
async fn exclusive_single_file_discard_drains_logged_detach_and_survives_slot_reuse() {
    with_repo(|repository| async move {
        let state = State::new();
        let dir = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("dir"),
            "dir",
        )
        .await;
        let mut victim = INVALID_NODE;
        for i in 0..(STEP_THRESHOLD + 4) {
            let name = format!("f{i:02}.txt");
            let id = add(&state, repository.clone(), dir, file(&name), &name).await;
            if i == 3 {
                victim = id;
            }
        }
        trigger_index(&state, &repository, dir).await;
        assert!(is_dir_indexed(&state, dir));
        let entries_before = indexed_entry_count(&state);

        node_discard_fused(state.clone(), repository.clone(), victim)
            .await
            .unwrap();
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f03.txt"))
                .await
                .is_err()
        );
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(indexed_entry_count(&state), entries_before - 1);

        let reused = add(
            &state,
            repository.clone(),
            dir,
            file("reused.txt"),
            "reused.txt",
        )
        .await;
        assert_eq!(reused, victim);
        assert!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f03.txt"))
                .await
                .is_err()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("reused.txt"))
                .await
                .unwrap(),
            reused
        );
        assert!(is_dir_indexed(&state, dir));
        assert_eq!(indexed_entry_count(&state), entries_before);
    })
    .await;
}
