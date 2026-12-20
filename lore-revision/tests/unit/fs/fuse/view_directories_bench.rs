// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! What deciding the directories a plain instance creates under a view costs a FUSE instance's
//! READDIR, against the listing build alone, on a synthetic tree of over a million directories.
//!
//! Run with:
//!     `cargo test -p lore-revision --release --test unit_fuse fs::fuse::view_directories_bench -- --ignored --nocapture`
#![allow(clippy::disallowed_methods)] // A benchmark's own runtime task; no command runs it.

use std::sync::Arc;
use std::time::Instant;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_revision::filter::FilterStates;
use lore_revision::fs::fuse::listing::Listing;
use lore_revision::fs::fuse::listing_cache::LISTING_BLOCK_BYTES;
use lore_revision::fs::fuse::listing_cache::LISTING_CACHE_BYTES;
use lore_revision::fs::fuse::listing_cache::ListingCache;
use lore_revision::fs::fuse::served::Served;
use lore_revision::fs::fuse::view::filter_states_from_packed;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;

use crate::helper::RepositoryContextCreationArgsExt as _;
use crate::helper::default_repository_creation_args;
use crate::helper::test_filter;
use crate::helper::test_store_create;

const FANOUT: u32 = 10;
const DEPTH: u32 = 6;
const CONTENT_EXTENSIONS: u32 = 100;

struct InMemoryBench;
impl lore_revision::repository::InMemoryContext for InMemoryBench {}

fn directory(name: &str) -> Node {
    Node {
        name_hash: hash_string(name),
        ..Default::default()
    }
}

fn file(name: &str) -> Node {
    Node {
        flags: NodeFlags::File.bits(),
        name_hash: hash_string(name),
        ..Default::default()
    }
}

fn mix(a: u64) -> u64 {
    let mut x = a.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 31;
    x.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

/// The names of a directory's subdirectories at `depth`, below `path`.
fn child_names(path: &str, depth: u32) -> Vec<String> {
    match (path, depth) {
        ("", _) => std::iter::once("a".to_string())
            .chain((1..FANOUT).map(|i| format!("t{i}")))
            .collect(),
        ("a", _) => ["b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .chain((4..FANOUT).map(|i| format!("d{i}")))
            .collect(),
        _ => (0..FANOUT).map(|i| format!("d{i}")).collect(),
    }
}

/// Whether the directory at `path` is one of the code subtrees, whose files a compile view
/// keeps.
fn in_code(path: &str) -> bool {
    path == "t1/d0" || path.starts_with("t1/d0/") || path == "t2/d0" || path.starts_with("t2/d0/")
}

/// Whether the few kept files outside the code subtrees sit in one top-level directory, as
/// configuration does, rather than spread over the tree: `LORE_BENCH_CLUSTERED`.
fn clustered() -> bool {
    std::env::var_os("LORE_BENCH_CLUSTERED").is_some()
}

/// The files of the directory at `path`, `depth` levels deep.
fn file_names(path: &str, depth: u32, seed: u64) -> Vec<String> {
    let count: u64 = if depth == DEPTH { 3 } else { 2 };
    let mut names = Vec::new();
    for i in 0..count {
        let h = mix(seed ^ i);
        if in_code(path) {
            names.push(format!("f{i}.{}", if i % 2 == 0 { "cpp" } else { "h" }));
        } else {
            names.push(format!("f{i}.c{:03}", h % u64::from(CONTENT_EXTENSIONS)));
        }
    }
    if depth == DEPTH && !in_code(path) {
        let h = mix(seed ^ 0xABCD);
        if h.is_multiple_of(200) && (!clustered() || path.starts_with("t3/")) {
            names.push("x.ini".to_string());
        }
        if path.starts_with("a/") && h % 1000 == 7 {
            names.push("run.bat".to_string());
        }
    }
    if path == "a/c" {
        names.push("file.txt".to_string());
    }
    names
}

async fn build(state: &State, repo: &Arc<RepositoryContext>) -> (u64, u64) {
    let mut directories = 1u64;
    let mut files = 0u64;
    let mut stack: Vec<(NodeID, String, u32)> = vec![(0, String::new(), 0)];
    while let Some((id, path, depth)) = stack.pop() {
        let seed = hash_string(&path);
        for name in file_names(&path, depth, seed) {
            state
                .node_add(repo.clone(), id, file(&name), &name)
                .await
                .expect("add file");
            files += 1;
        }
        if depth == DEPTH {
            continue;
        }
        for name in child_names(&path, depth).into_iter().rev() {
            let child = state
                .node_add(repo.clone(), id, directory(&name), &name)
                .await
                .expect("add directory");
            directories += 1;
            let child_path = if path.is_empty() {
                name
            } else {
                format!("{path}/{name}")
            };
            stack.push((child, child_path, depth + 1));
        }
    }
    (directories, files)
}

fn compile_view() -> Vec<String> {
    let mut rules: Vec<String> = (0..CONTENT_EXTENSIONS)
        .map(|k| format!("*.c{k:03}"))
        .collect();
    for path in [
        "/t3/d1/d2/",
        "/t4/d9/",
        "*.tmp",
        "*.pdb",
        "Intermediate/",
        "/t5/d5/d5/d5/",
        "*.obj",
        "*.log",
        "/t6/d0/d0/",
        "Saved/",
    ] {
        rules.push(path.to_string());
    }
    rules
}

fn example_view() -> Vec<String> {
    ["**", "!/a/**/*.bat", "!/a/b/", "!/a/c/file.txt"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn sparse_view() -> Vec<String> {
    ["**", "!/t1/d0/", "!/t3/d2/d2/", "!/t4/d1/d1/d1/x.ini"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn context(
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
    view: &[String],
) -> Arc<RepositoryContext> {
    let view: Vec<&str> = view.iter().map(String::as_str).collect();
    Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable, mutable)
            .with_filter(Arc::new(test_filter(&[], &view))),
    ))
}

/// A fresh mount's served State of `signature` under `repo`: read back, no block decoded.
async fn fresh(repo: &Arc<RepositoryContext>, signature: lore_base::types::Hash) -> Served {
    let state = State::deserialize(repo.clone(), signature)
        .await
        .expect("deserialize");
    Served::new(
        state,
        repo.clone(),
        Arc::new(ListingCache::new(LISTING_CACHE_BYTES, LISTING_BLOCK_BYTES)),
    )
}

/// Every node block of `served`'s State, decoded with its name table and held.
async fn decode_all(served: &Served) -> Vec<Arc<NodeBlock>> {
    let count = served
        .state
        .tree(served.repository.clone())
        .await
        .expect("tree")
        .block_count;
    let mut held = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        held.push(
            served
                .state
                .block_with_nametable(served.repository.clone(), index)
                .await
                .expect("block"),
        );
    }
    held
}

/// The node and view states of the directory at `path`, stepped from the root's listing
/// down as LOOKUP steps; `None` where the view excludes a directory on the way whole.
async fn directory_at(served: &Served, path: &str) -> Option<(NodeID, FilterStates, RelativePath)> {
    let mut node = ROOT_NODE;
    let mut states = FilterStates::ROOT;
    let mut walked = RelativePath::new();
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let listing = Listing::build(served, node, states, &walked)
            .await
            .expect("build");
        let index = listing.find(name.as_bytes())?;
        let entry = listing.entry(index);
        states = filter_states_from_packed(entry.filter_state, entry.view_line);
        node = listing.node_ids[index];
        walked = walked.join(name);
    }
    Some((node, states, walked))
}

/// A READDIR of the directory `at` under `served`: the listing build, then the decision of
/// each directory it leaves to what lies below it; the listing, the build's time, and the
/// decision's wall and process CPU time, in ms.
async fn readdir(
    served: &Served,
    (node, states, path): &(NodeID, FilterStates, RelativePath),
) -> (Arc<Listing>, f64, (f64, f64)) {
    let started = Instant::now();
    let listing = Listing::build(served, *node, *states, path)
        .await
        .expect("build");
    let built = ms(started);
    let started = Instant::now();
    let cpu = cpu_ms();
    let _ = listing
        .left_out_deciding(served, path, &|| true)
        .await
        .expect("decide");
    (listing, built, (ms(started), cpu_ms() - cpu))
}

/// The user and system CPU time this process has used, in ms.
fn cpu_ms() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes the whole struct for RUSAGE_SELF.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let ms = |time: libc::timeval| time.tv_sec as f64 * 1e3 + time.tv_usec as f64 / 1e3;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

/// The bytes `listing` holds for its answers: two bits per row of a listing that leaves a row
/// to what lies below it.
fn answer_bytes(listing: &Listing) -> usize {
    if listing.leaves_any_below() {
        listing.len().div_ceil(32) * 8
    } else {
        0
    }
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1e3
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run on demand with --ignored"]
async fn view_directory_decisions() {
    let (immutable, mutable, execution) = test_store_create().await.expect("stores");
    runtime()
        .spawn(LORE_CONTEXT.scope(execution, async move {
            let plain = context(immutable.clone(), mutable.clone(), &[]);
            let built = State::new();
            let start = Instant::now();
            let (directories, files) = build(&built, &plain).await;
            let token = lore_revision::repository::RepositoryWriteToken::in_memory(&InMemoryBench);
            let signature = built.serialize(plain.clone(), &token).await.expect("serialize");
            drop(built);
            println!(
                "tree: {directories} directories, {files} files, built in {:.1} s",
                start.elapsed().as_secs_f64()
            );

            for (label, view) in [
                ("no view", Vec::new()),
                ("compile view (110 rules)", compile_view()),
                ("example view", example_view()),
                ("sparse view", sparse_view()),
            ] {
                let repo = context(immutable.clone(), mutable.clone(), &view);
                let served = fresh(&repo, signature).await;
                println!(
                    "{label}: decoding every one of {} node blocks {:.0} ms",
                    decode_all(&served).await.len(),
                    {
                        let served = fresh(&repo, signature).await;
                        let started = Instant::now();
                        let _ = decode_all(&served).await;
                        ms(started)
                    }
                );
                let probes = ["", "a", "t1", "t5/d3/d3"];
                for probe in probes {
                    let served = fresh(&repo, signature).await;
                    let Some(at) = directory_at(&served, probe).await else {
                        continue;
                    };
                    let (listing, build_cold, (decide_cold, cpu_cold)) = readdir(&served, &at).await;
                    let left_out = listing.left_out().expect("recorded");
                    let unlisted = (0..listing.len()).filter(|&index| left_out.holds(&listing, index)).count();
                    let started = Instant::now();
                    let _ = listing.left_out();
                    let again = ms(started);
                    let served = fresh(&repo, signature).await;
                    let held = decode_all(&served).await;
                    let (_, build_held, (decide_held, _)) = readdir(&served, &at).await;
                    drop(held);
                    println!(
                        "  /{probe:<10} {} rows, {unlisted} left out | build cold {build_cold:.3} ms, decision cold {decide_cold:.1} ms wall, {cpu_cold:.0} ms CPU | blocks decoded: build {build_held:.3} ms, decision {decide_held:.1} ms | answers recorded {again:.4} ms, {} B",
                        listing.len(),
                        answer_bytes(&listing),
                    );
                }

                let served = fresh(&repo, signature).await;
                let mut order = String::new();
                let mut bytes = 0;
                for probe in probes {
                    let Some(at) = directory_at(&served, probe).await else {
                        continue;
                    };
                    let started = Instant::now();
                    let (listing, _, _) = readdir(&served, &at).await;
                    bytes += answer_bytes(&listing);
                    order += &format!(" /{probe} {:.1} ms,", ms(started));
                }
                println!("  in order, cold:{order} {bytes} B of answers");

                let served = fresh(&repo, signature).await;
                let mut stack = vec![(ROOT_NODE, FilterStates::ROOT, RelativePath::new())];
                let (mut listed, mut bytes) = (0u64, 0usize);
                let started = Instant::now();
                while let Some(at) = stack.pop() {
                    let (listing, _, _) = readdir(&served, &at).await;
                    listed += 1;
                    bytes += answer_bytes(&listing);
                    let unlisted = listing.left_out().expect("recorded");
                    for index in 0..listing.len() {
                        let entry = listing.entry(index);
                        let hidden = entry.flags & lore_revision::fs::fuse::listing::entry_flags::VIEW_EXCLUDED != 0
                            || unlisted.holds(&listing, index);
                        if entry.flags & lore_revision::fs::fuse::listing::entry_flags::IS_DIR == 0 || hidden {
                            continue;
                        }
                        let name = std::str::from_utf8(listing.name(index)).expect("name");
                        stack.push((
                            listing.node_ids[index],
                            filter_states_from_packed(entry.filter_state, entry.view_line),
                            at.2.join(name),
                        ));
                    }
                }
                println!(
                    "  every listed directory read: {listed} directories in {:.0} ms, {bytes} B of answers",
                    ms(started)
                );

                let state = State::deserialize(repo.clone(), signature).await.expect("deserialize");
                let started = Instant::now();
                let warmed = lore_revision::repository::clone::warm_tree(
                    repo.clone(),
                    state.clone(),
                    u32::MAX,
                    Arc::new(|| false),
                )
                .await
                .expect("warm");
                println!(
                    "  warm-up walk of the whole view: {} directories, {} blocks, {:.0} ms",
                    warmed.directories,
                    warmed.blocks,
                    ms(started)
                );
            }
        }))
        .await
        .expect("benchmark task");
}
