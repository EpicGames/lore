// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Deterministic schedules exercising `LookupIndex` under `state-hooks`: a wide directory's index
//! probe and build interleaved with concurrent attaches, detaches, renames, replacing reattaches,
//! and exclusive discards, judged by the State model and invariants on every interleaving.

use std::sync::Arc;

use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::NodeIDExt;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Detach;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_revision::state::lookup_index::test_util::STEP_THRESHOLD;
use lore_revision::state::lookup_index::test_util::is_dir_indexed;
use lore_storage::hash::hash_string;

use crate::harness::catalogue::modelled::Modelling;
use crate::harness::catalogue::ops;
use crate::harness::fixtures::Tree;
use crate::harness::invariants::Rules;
use crate::harness::model::Modelled;
use crate::harness::scheduler::Exploration;
use crate::harness::scheduler::Scenario;

struct WideContext {
    tree: Tree,
    dir: NodeID,
}

impl Modelled for WideContext {
    fn states(&self) -> Vec<(Arc<State>, Arc<RepositoryContext>)> {
        self.tree.states()
    }
}

async fn wide_tree(pre_index: bool) -> WideContext {
    let width = STEP_THRESHOLD + 4;
    let mut paths: Vec<String> = (0..width).map(|i| format!("d/f{i:02}")).collect();
    paths.push("e/mover".to_string());
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let tree = Tree::new(&refs).await;
    let dir = tree.id("d");
    if pre_index {
        for _ in 0..2 {
            assert!(
                tree.state
                    .find_subnode(tree.repository.clone(), dir, hash_string("__warm__"))
                    .await
                    .is_err()
            );
        }
        assert!(is_dir_indexed(&tree.state, dir));
    } else {
        // Record `dir` in `seen_slow` once so the next slow find in the scenario starts a build.
        assert!(
            tree.state
                .find_subnode(tree.repository.clone(), dir, hash_string("__warm__"))
                .await
                .is_err()
        );
        assert!(!is_dir_indexed(&tree.state, dir));
    }
    WideContext { tree, dir }
}

/// Wide directory `d` whose children span two node blocks so `build_lookup_index`'s `walk_children`
/// crosses a block boundary and reaches `Point::IterStep` mid-listing.
async fn spread_wide_tree() -> WideContext {
    let half = (STEP_THRESHOLD / 2) + 2;
    let before: Vec<String> = (0..half).map(|i| format!("d/f{i:02}")).collect();
    let after: Vec<String> = (half..(half * 2)).map(|i| format!("d/f{i:02}")).collect();
    let before_refs: Vec<&str> = before.iter().map(String::as_str).collect();
    let after_refs: Vec<&str> = after.iter().map(String::as_str).collect();
    let tree = Tree::spread(&before_refs, "filler", &after_refs).await;
    let dir = tree.id("d");
    // First slow scan records `dir` in `seen_slow` so the scenario's find builds the index.
    assert!(
        tree.state
            .find_subnode(tree.repository.clone(), dir, hash_string("__warm__"))
            .await
            .is_err()
    );
    assert!(!is_dir_indexed(&tree.state, dir));
    WideContext { tree, dir }
}

fn bounded(preemptions: usize) -> Exploration {
    Exploration {
        sleep_sets: false,
        preemptions,
        deepening: false,
        ..Exploration::default()
    }
}

/// An indexed lookup racing a concurrent create and detach on the same directory drains the
/// directory's `ChainLog` in order and always answers a node that held the name in its span.
#[test]
fn indexed_find_beside_create_and_detach_answers_consistently() {
    crate::explored(
        Scenario {
            name: "lookup_index: find beside create and detach",
            setup: Box::new(|| Box::pin(wide_tree(true))),
            ops: vec![
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let _ = ops::checked_create(&c.tree, c.dir, "added").await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let victim = c.tree.id("d/f00");
                        let _ = c
                            .tree
                            .state
                            .node_detach(c.tree.repository.clone(), victim, Detach::Always)
                            .await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let _ = ops::find(&c.tree, c.dir, "added").await;
                        let _ = ops::find(&c.tree, c.dir, "f00").await;
                    })
                }),
            ],
            cancellable: vec![],
            check: Box::new(|c| {
                Box::pin(async move {
                    crate::holding(&c.tree.state, &c.tree.repository, Rules::default()).await;
                })
            }),
        },
        Modelling::default(),
        bounded(3),
    );
}

/// An in-flight `build_lookup_index` spanning two node blocks (hitting `Point::IterStep`
/// mid-listing) racing a concurrent create and rename either discards the stale snapshot or
/// catches up cleanly via the `ChainLog` on the next lookup.
#[test]
fn index_build_racing_create_and_rename_stays_consistent() {
    crate::explored(
        Scenario {
            name: "lookup_index: build racing create and rename",
            setup: Box::new(|| Box::pin(spread_wide_tree())),
            ops: vec![
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        // Triggers `build_lookup_index` on the second slow scan of `dir`.
                        let _ = ops::find(&c.tree, c.dir, "__build__").await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let _ = ops::checked_create(&c.tree, c.dir, "racer").await;
                        let victim = c.tree.id("d/f01");
                        let _ = c
                            .tree
                            .state
                            .node_rename(
                                c.tree.repository.clone(),
                                victim,
                                NameChange::Rename("f01_renamed"),
                            )
                            .await;
                    })
                }),
            ],
            cancellable: vec![0],
            check: Box::new(|c| {
                Box::pin(async move {
                    let racer = c
                        .tree
                        .state
                        .find_subnode(c.tree.repository.clone(), c.dir, hash_string("racer"))
                        .await
                        .expect("racer must be visible after build race");
                    assert!(racer.is_valid_node_id());
                    assert!(
                        c.tree
                            .state
                            .find_subnode(c.tree.repository.clone(), c.dir, hash_string("f01"))
                            .await
                            .is_err(),
                        "old name must not be visible after rename"
                    );
                    let renamed = c
                        .tree
                        .state
                        .find_subnode(c.tree.repository.clone(), c.dir, hash_string("f01_renamed"))
                        .await
                        .expect("renamed node must be visible");
                    assert_eq!(renamed, c.tree.id("d/f01"));
                    crate::holding(&c.tree.state, &c.tree.repository, Rules::default()).await;
                })
            }),
        },
        Modelling::default(),
        bounded(2),
    );
}

/// An indexed lookup racing a replacing reattach always sees one of the two holders (the contract's
/// Replacing) and settles on the mover once the reattach finishes.
#[test]
fn indexed_find_beside_replacing_reattach_sees_a_holder() {
    crate::explored(
        Scenario {
            name: "lookup_index: find beside replacing reattach",
            setup: Box::new(|| Box::pin(wide_tree(true))),
            ops: vec![
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let _ = c
                            .tree
                            .state
                            .node_reattach_replacing(
                                c.tree.repository.clone(),
                                c.tree.id("e/mover"),
                                c.dir,
                                "f02",
                                c.tree.id("d/f02"),
                            )
                            .await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let found = ops::find(&c.tree, c.dir, "f02")
                            .await
                            .expect("f02 must be held throughout replacing reattach");
                        assert!(found == c.tree.id("d/f02") || found == c.tree.id("e/mover"));
                    })
                }),
            ],
            cancellable: vec![1],
            check: Box::new(|c| {
                Box::pin(async move {
                    let found = c
                        .tree
                        .state
                        .find_subnode(c.tree.repository.clone(), c.dir, hash_string("f02"))
                        .await
                        .expect("mover holds f02 after replacing reattach");
                    assert_eq!(found, c.tree.id("e/mover"));
                    crate::holding(&c.tree.state, &c.tree.repository, Rules::default()).await;
                })
            }),
        },
        Modelling::default(),
        bounded(4),
    );
}

/// A live lookup (`find_live_subnode`) in an indexed directory racing a concurrent move of a
/// live same-hash sibling followed by a `StagedDelete` mark of the prior holder always sees a
/// live node (never returns `staged_delete = true` when a live holder existed throughout).
#[test]
fn indexed_live_find_beside_reattach_and_delete_mark_always_sees_live() {
    crate::explored(
        Scenario {
            name: "lookup_index: find_live_subnode beside move + staged-delete mark",
            setup: Box::new(|| Box::pin(wide_tree(true))),
            ops: vec![
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        // Move a live node into `d` under the same hash as `f02`, then mark the
                        // original `f02` staged-deleted. A live node for `f02`'s hash exists at
                        // every instant.
                        let _ = c
                            .tree
                            .state
                            .node_move(
                                c.tree.repository.clone(),
                                c.tree.id("e/mover"),
                                c.dir,
                                NameChange::Rename("F02"),
                                Mark::staged(NodeFlags::StagedMove, true),
                            )
                            .await;
                        let _ = c
                            .tree
                            .state
                            .node_mark(
                                &c.tree.repository,
                                c.tree.id("d/f02"),
                                Mark::staged(NodeFlags::StagedDelete, true),
                            )
                            .await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let (id, staged_delete) = c
                            .tree
                            .state
                            .find_live_subnode(c.tree.repository.clone(), c.dir, hash_string("f02"))
                            .await
                            .expect("a live holder exists throughout");
                        assert!(
                            !staged_delete,
                            "find_live_subnode returned staged-deleted {id} while a live holder \
                             existed throughout"
                        );
                        assert!(id == c.tree.id("d/f02") || id == c.tree.id("e/mover"));
                    })
                }),
            ],
            cancellable: vec![1],
            check: Box::new(|c| {
                Box::pin(async move {
                    let (id, staged_delete) = c
                        .tree
                        .state
                        .find_live_subnode(c.tree.repository.clone(), c.dir, hash_string("f02"))
                        .await
                        .expect("moved live node holds f02's hash");
                    assert_eq!((id, staged_delete), (c.tree.id("e/mover"), false));
                    crate::holding(&c.tree.state, &c.tree.repository, Rules::default()).await;
                })
            }),
        },
        Modelling::default(),
        bounded(3),
    );
}

/// An indexed lookup whose candidate block was evicted enters `resolve_lookup_index_slow`; racing
/// a concurrent detach of that candidate and create of a sibling rechecks `log_seq` and resolves
/// consistently.
#[test]
fn indexed_slow_probe_after_block_eviction_racing_mutations_stays_consistent() {
    crate::explored(
        Scenario {
            name: "lookup_index: slow probe after block eviction racing mutations",
            setup: Box::new(|| {
                Box::pin(async {
                    let half = (STEP_THRESHOLD / 2) + 2;
                    let before: Vec<String> = (0..half).map(|i| format!("d/f{i:02}")).collect();
                    let after: Vec<String> =
                        (half..(half * 2)).map(|i| format!("d/f{i:02}")).collect();
                    let before_refs: Vec<&str> = before.iter().map(String::as_str).collect();
                    let after_refs: Vec<&str> = after.iter().map(String::as_str).collect();
                    let tree = Tree::spread(&before_refs, "filler", &after_refs)
                        .await
                        .reloaded()
                        .await;
                    let dir = tree.id("d");
                    for _ in 0..2 {
                        assert!(
                            tree.state
                                .find_subnode(
                                    tree.repository.clone(),
                                    dir,
                                    hash_string("__warm__"),
                                )
                                .await
                                .is_err()
                        );
                    }
                    assert!(is_dir_indexed(&tree.state, dir));
                    // Evict clean blocks from the runtime table so the candidate block in `after`
                    // must be reloaded asynchronously through `resolve_lookup_index_slow`.
                    tree.state.evict_blocks_for_tests();
                    let target = format!("d/f{:02}", (STEP_THRESHOLD / 2) + 3);
                    assert!(
                        tree.state
                            .resident_block(NodeBlock::index(tree.id(&target)))
                            .is_none(),
                        "candidate block must be evicted so lookup enters resolve_lookup_index_slow"
                    );
                    WideContext { tree, dir }
                })
            }),
            ops: vec![
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let target_name = format!("f{:02}", (STEP_THRESHOLD / 2) + 3);
                        let _ = ops::find(&c.tree, c.dir, &target_name).await;
                    })
                }),
                Box::new(|c: Arc<WideContext>| {
                    Box::pin(async move {
                        let target = format!("d/f{:02}", (STEP_THRESHOLD / 2) + 3);
                        let _ = c
                            .tree
                            .state
                            .node_detach(
                                c.tree.repository.clone(),
                                c.tree.id(&target),
                                Detach::Always,
                            )
                            .await;
                        let _ = ops::checked_create(&c.tree, c.dir, "added_during_slow").await;
                    })
                }),
            ],
            cancellable: vec![0],
            check: Box::new(|c| {
                Box::pin(async move {
                    let target_name = format!("f{:02}", (STEP_THRESHOLD / 2) + 3);
                    assert!(
                        c.tree
                            .state
                            .find_subnode(
                                c.tree.repository.clone(),
                                c.dir,
                                hash_string(&target_name),
                            )
                            .await
                            .is_err()
                    );
                    assert!(
                        c.tree
                            .state
                            .find_subnode(
                                c.tree.repository.clone(),
                                c.dir,
                                hash_string("added_during_slow"),
                            )
                            .await
                            .is_ok()
                    );
                    crate::holding(&c.tree.state, &c.tree.repository, Rules::default()).await;
                })
            }),
        },
        Modelling::default(),
        bounded(3),
    );
}
