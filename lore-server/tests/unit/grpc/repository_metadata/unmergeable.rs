// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The server's decision of a file's unmergeability, against the extension list a request reads
//! from the stored metadata: what it answers, and what it costs per file, measured on a large
//! tree.
//!
//! Run the measurement with:
//!     `cargo test -p lore-server-tests --release --test unit_grpc -- grpc::repository_metadata::unmergeable --ignored --nocapture`
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository::UNMERGEABLE;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::read_counting;
use lore_revision::state::read_counting::CountedRead;
use lore_revision::unmergeable::Unmergeability;
use lore_revision::unmergeable::UnmergeableSource;
use lore_revision::unmergeable::decide;
use lore_server::grpc::get_write_token;
use lore_server::grpc::repository_metadata::lock_policy;
use lore_storage::hash::hash_string;

use super::Fixture;
use super::Surface;
use super::metadata;
use super::with_fixture;
use crate::store::test_support::store_repository_metadata;

/// The mode of a file that carries no decision of its own.
const AUTO: u16 = 0;
/// The mode of a file decided mergeable.
const DECIDED_MERGEABLE: u16 = NodeFileMode::UnmergeableSet.bits();
/// The mode of a file decided unmergeable.
const DECIDED_UNMERGEABLE: u16 = NodeFileMode::UNMERGEABLE;

/// A record named `name`, a file holding `mode` or a directory.
fn record(name: &str, file: bool, mode: u16) -> Node {
    Node {
        flags: if file {
            NodeFlags::File.bits()
        } else {
            NodeFlags::NoFlags.bits()
        },
        mode,
        name_hash: hash_string(name),
        ..Default::default()
    }
}

/// Writes `list` as the fixture's unmergeable key, without authentication.
async fn write_list(fixture: &Fixture, list: &str) {
    fixture
        .write(Surface::V1, None, &metadata("a", Some(list)))
        .await
        .expect("the list writes");
}

/// `state` as written to `repository` and read back, so its blocks and name tables load from the
/// store as a request's do.
async fn reload(repository: &Arc<RepositoryContext>, state: &Arc<State>) -> Arc<State> {
    let signature = state
        .serialize(repository.clone(), &get_write_token())
        .await
        .expect("the State serializes");
    State::deserialize(repository.clone(), signature)
        .await
        .expect("the State loads")
}

/// What deciding a set of files cost.
#[derive(Debug, Default)]
struct Cost {
    files: u64,
    name_reads: u64,
    list_read: Duration,
    elapsed: Duration,
}

/// Decides each of `files` as one request does: the extension list once from the stored
/// metadata, then each file's record and its decision. Counts the name-table reads on this
/// thread, so it runs on a current-thread runtime.
async fn decide_all(
    repository: &Arc<RepositoryContext>,
    state: &State,
    files: &[NodeID],
) -> (Cost, Vec<Unmergeability>) {
    let _counting = read_counting::count(CountedRead::Name);
    let names = read_counting::thread_count(CountedRead::Name);
    let started = Instant::now();
    let extensions = lock_policy(repository.clone())
        .await
        .expect("the list reads")
        .extensions;
    let list_read = started.elapsed();
    let mut decisions = Vec::with_capacity(files.len());
    for &file in files {
        let node = state
            .node(repository.clone(), file)
            .await
            .expect("the record reads");
        decisions.push(
            decide(state, repository, file, &node, &extensions)
                .await
                .expect("the decision reads"),
        );
    }
    let cost = Cost {
        files: files.len() as u64,
        name_reads: read_counting::thread_count(CountedRead::Name) - names,
        list_read,
        elapsed: started.elapsed(),
    };
    (cost, decisions)
}

fn decided(unmergeable: bool, source: UnmergeableSource) -> Unmergeability {
    Unmergeability {
        unmergeable,
        source,
    }
}

/// A file on auto takes the answer of the list its request reads from the stored metadata, so a
/// list written since the last request decides the next one, and each such file reads its name
/// once.
#[tokio::test(flavor = "current_thread")]
async fn a_request_decides_against_the_stored_list() {
    with_fixture(metadata("a", None), async |fixture| {
        let repository = fixture.context();
        let state = State::new();
        let mut files = Vec::new();
        for name in ["auto.psd", "auto.txt"] {
            files.push(
                state
                    .node_add(
                        repository.clone(),
                        ROOT_NODE,
                        record(name, true, AUTO),
                        name,
                    )
                    .await
                    .expect("the file adds"),
            );
        }
        let state = reload(&repository, &state).await;
        let listed = decided(true, UnmergeableSource::ExtensionList);
        let neither = decided(false, UnmergeableSource::Neither);
        for (list, expected) in [("psd", [listed, neither]), ("txt", [neither, listed])] {
            write_list(&fixture, list).await;
            let (cost, decisions) = decide_all(&repository, &state, &files).await;
            assert_eq!(decisions, expected, "against {list:?}");
            assert_eq!(cost.name_reads, 2, "one name read per file on auto");
        }
    })
    .await;
}

/// A stored value under the unmergeable key that isn't text reads as an empty list, so a request
/// is served and no file is unmergeable by it.
#[tokio::test]
async fn a_value_that_is_no_text_reads_as_an_empty_list() {
    with_fixture(metadata("a", None), async |fixture| {
        let repository = fixture.context();
        for (value, kind) in [
            (&b"\xff\xfe"[..], MetadataType::String),
            (&b"psd"[..], MetadataType::Binary),
        ] {
            let mut stored = metadata("a", None);
            stored
                .set_typed(UNMERGEABLE, value, kind)
                .expect("the value sets");
            store_repository_metadata(&repository, &stored).await;
            let extensions = lock_policy(repository.clone())
                .await
                .expect("the list reads")
                .extensions;
            assert!(extensions.is_empty(), "{value:?} as {kind:?}");
        }
    })
    .await;
}

/// Files in the wide directory and at each level of the deep chain.
const WIDE_FILES: u32 = 50_000;
const DEPTH: u32 = 200;
const FILES_PER_LEVEL: u32 = 250;

/// The extension and mode of the `index`th file: four extensions in turn, and every fourth file
/// decided, mergeable and unmergeable in turn.
fn file_kind(index: u32) -> (&'static str, u16) {
    let extension = ["psd", "txt", "uasset", "tar.gz"][(index % 4) as usize];
    let mode = match index % 8 {
        3 => DECIDED_MERGEABLE,
        7 => DECIDED_UNMERGEABLE,
        _ => AUTO,
    };
    (extension, mode)
}

/// Builds a tree of a directory holding [`WIDE_FILES`] files and a chain of [`DEPTH`]
/// directories each holding [`FILES_PER_LEVEL`], answering the files and how many are on auto.
async fn large_tree(repository: &Arc<RepositoryContext>, state: &State) -> (Vec<NodeID>, u64) {
    let mut files = Vec::new();
    let mut auto = 0;
    let mut index = 0u32;
    let mut add_files = async |parent: NodeID, count: u32, files: &mut Vec<NodeID>| {
        for _ in 0..count {
            let (extension, mode) = file_kind(index);
            let name = format!("file{index:07}.{extension}");
            files.push(
                state
                    .node_add(repository.clone(), parent, record(&name, true, mode), &name)
                    .await
                    .expect("the file adds"),
            );
            auto += u64::from(mode == AUTO);
            index += 1;
        }
    };
    let wide = state
        .node_add(
            repository.clone(),
            ROOT_NODE,
            record("wide", false, 0),
            "wide",
        )
        .await
        .expect("the directory adds");
    add_files(wide, WIDE_FILES, &mut files).await;
    let mut parent = ROOT_NODE;
    for level in 0..DEPTH {
        let name = format!("level{level:03}");
        parent = state
            .node_add(repository.clone(), parent, record(&name, false, 0), &name)
            .await
            .expect("the directory adds");
        add_files(parent, FILES_PER_LEVEL, &mut files).await;
    }
    (files, auto)
}

fn report(label: &str, cost: &Cost) {
    let files = cost.files as f64;
    println!(
        "  {label:<34} {:>7} files {:>7} name reads ({:.3}/file) list read {:>7.1} µs {:>9.3} ms {:>7.1} ns/file",
        cost.files,
        cost.name_reads,
        cost.name_reads as f64 / files,
        cost.list_read.as_secs_f64() * 1_000_000.0,
        cost.elapsed.as_secs_f64() * 1_000.0,
        cost.elapsed.as_nanos() as f64 / files,
    );
}

/// The cost of deciding every file of a deep and wide tree of 100,000 files, a quarter of them
/// with a decision of their own, against an empty and a non-empty list, on a revision read afresh
/// and again on the same one. Each file costs its record and at most one name-table read, and the
/// request one read of the stored metadata.
#[tokio::test(flavor = "current_thread")]
#[ignore = "benchmark: run on demand with --ignored"]
async fn deciding_a_large_tree() {
    with_fixture(metadata("a", None), async |fixture| {
        let repository = fixture.context();
        let built = State::new();
        let (files, auto) = large_tree(&repository, &built).await;
        let decided_files = files.len() as u64 - auto;
        println!(
            "tree: {} files ({auto} on auto, {decided_files} decided), a directory of {WIDE_FILES} and a chain {DEPTH} deep of {FILES_PER_LEVEL} each",
            files.len()
        );
        for list in ["", "psd,uasset,tar.gz,fbx"] {
            write_list(&fixture, list).await;
            let state = reload(&repository, &built).await;
            let (cold, _) = decide_all(&repository, &state, &files).await;
            let (warm, _) = decide_all(&repository, &state, &files).await;
            report(&format!("list {list:?}, revision read afresh"), &cold);
            report(&format!("list {list:?}, revision loaded"), &warm);
            let wide = WIDE_FILES as usize;
            let half = wide + (DEPTH / 2 * FILES_PER_LEVEL) as usize;
            for (label, slice) in [
                ("  of them, the wide directory", &files[..wide]),
                ("  of them, chain levels 1-100", &files[wide..half]),
                ("  of them, chain levels 101-200", &files[half..]),
            ] {
                report(label, &decide_all(&repository, &state, slice).await.0);
            }
            let names = if list.is_empty() { 0 } else { auto };
            for cost in [&cold, &warm] {
                assert_eq!(cost.name_reads, names, "one name read per file on auto");
            }
        }
    })
    .await;
}
