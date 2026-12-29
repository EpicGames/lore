// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Timing for what a lock request resolves at a revision: a file by its node ID against a lookup
//! by path, in a flat directory of 100,000 files, and a node ID back to its path, in that flat
//! directory and in 256 directories four levels deep.
//!
//! Run with:
//!     `cargo test -p lore-revision --release --test standalone -- lock_scale_bench:: --ignored --nocapture --test-threads 1`
//!
//! A process of its own, as it reports timings, which other tests running in the process would
//! distort.

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use lore_base::types::Hash;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use crate::helper::in_memory::add;
use crate::helper::in_memory::bench;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::revision_state;

const FILES: usize = 100_000;

/// The files sampled from a tree, spread over it.
const SAMPLED: usize = 1_000;

/// `state` with [`FILES`] files added in turn to each of `directories`, its nodes and paths,
/// committed and read back: the revision's state and a sample of its files' nodes and paths.
async fn committed(
    repository: &Arc<RepositoryContext>,
    state: Arc<State>,
    directories: &[(NodeID, String)],
) -> (Arc<State>, Vec<(NodeID, String)>) {
    let mut sample = Vec::with_capacity(SAMPLED);
    for index in 0..FILES {
        let (parent, prefix) = &directories[index % directories.len()];
        let name = format!("f{index:06}.bin");
        let node = add(&state, repository.clone(), *parent, file(&name), &name).await;
        if index % (FILES / SAMPLED) == 0 {
            sample.push((node, format!("{prefix}{name}")));
        }
    }
    let revision = commit(repository, &state, Hash::default(), branch_id()).await;
    (revision_state(repository, revision).await, sample)
}

/// The mean time of one of `sample`'s calls to `run`, over `rounds` passes, after one to warm up.
async fn per_call<Fut: Future<Output = ()>>(
    sample: &[(NodeID, String)],
    rounds: u32,
    mut run: impl FnMut(NodeID, &str) -> Fut,
) -> Duration {
    for (node, path) in sample {
        run(*node, path).await;
    }
    let start = Instant::now();
    for _ in 0..rounds {
        for (node, path) in sample {
            run(*node, path).await;
        }
    }
    start.elapsed() / (rounds * sample.len() as u32)
}

/// Resolves the sampled files of a flat directory of 100,000 by node ID and by path, and spells
/// their paths from their node IDs.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn resolving_a_file_by_node_id_and_by_path() {
    lore_base::own_process!();
    bench(|repository| async move {
        let state = State::new();
        let flat = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("flat"),
            "flat",
        )
        .await;
        let (state, sample) = committed(&repository, state, &[(flat, "flat/".to_string())]).await;
        let by_node = per_call(&sample, 100, |node, _| {
            let state = &state;
            let repository = repository.clone();
            async move {
                state
                    .node(repository, node)
                    .await
                    .expect("Failed to read the node");
            }
        })
        .await;
        let by_path = per_call(&sample, 3, |node, path| {
            let state = state.clone();
            let repository = repository.clone();
            let path = path.to_string();
            async move {
                let found = state
                    .find_node_link(repository, &path)
                    .await
                    .expect("Failed to find the path");
                assert_eq!(found.node, node);
            }
        })
        .await;
        let spelled = per_call(&sample, 100, |node, _| {
            let state = state.clone();
            let repository = repository.clone();
            async move {
                state.node_path(repository, node).await.expect("A path");
            }
        })
        .await;
        println!(
            "Flat directory of {FILES}: by node ID {} ns, by path {:.1} µs, node ID to path {} ns",
            by_node.as_nanos(),
            by_path.as_secs_f64() * 1e6,
            spelled.as_nanos()
        );
    });
}

/// Spells the paths of sampled files of 256 directories four levels deep from their node IDs.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn spelling_a_path_from_a_node_id_four_levels_deep() {
    lore_base::own_process!();
    bench(|repository| async move {
        let state = State::new();
        let mut level = vec![(ROOT_NODE, String::new())];
        for depth in 0..4 {
            let mut next = Vec::with_capacity(level.len() * 4);
            for (parent, prefix) in &level {
                for branch in 0..4 {
                    let name = format!("l{depth}{branch}");
                    let node =
                        add(&state, repository.clone(), *parent, directory(&name), &name).await;
                    next.push((node, format!("{prefix}{name}/")));
                }
            }
            level = next;
        }
        assert_eq!(level.len(), 256);
        let (state, sample) = committed(&repository, state, &level).await;
        let spelled = per_call(&sample, 100, |node, path| {
            let state = state.clone();
            let repository = repository.clone();
            let path = path.to_string();
            async move {
                assert_eq!(
                    state.node_path(repository, node).await.expect("A path"),
                    path
                );
            }
        })
        .await;
        println!(
            "256 directories at depth 4, {FILES} files: node ID to path {} ns",
            spelled.as_nanos()
        );
    });
}
