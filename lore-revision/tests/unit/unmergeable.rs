// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests for deciding a file's unmergeability from the flags of its mode and the repository's
//! extension list.

use std::sync::Arc;

use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::read_counting;
use lore_revision::state::read_counting::CountedRead;
use lore_revision::unmergeable::Unmergeability;
use lore_revision::unmergeable::UnmergeableExtensions;
use lore_revision::unmergeable::UnmergeableSource;
use lore_revision::unmergeable::decide;

use crate::state::add;
use crate::state::directory;
use crate::state::file;
use crate::state::with_state;

const UNMERGEABLE: u16 = NodeFileMode::UNMERGEABLE;
const MERGEABLE: u16 = NodeFileMode::UnmergeableSet.bits();
const AUTO: u16 = 0;

fn decided(unmergeable: bool, source: UnmergeableSource) -> Unmergeability {
    Unmergeability {
        unmergeable,
        source,
    }
}

/// A file record named `name` whose mode holds `flags`.
fn file_with(name: &str, flags: u16) -> Node {
    Node {
        mode: flags,
        ..file(name)
    }
}

/// Adds a file named `name` whose mode holds `flags` at the root and decides it against `list`.
async fn decide_added(
    state: &State,
    repository: &Arc<RepositoryContext>,
    name: &str,
    flags: u16,
    list: &str,
) -> Unmergeability {
    let record = file_with(name, flags);
    let node = add(state, repository, ROOT_NODE, record, name).await;
    decide(
        state,
        repository,
        node,
        &record,
        &UnmergeableExtensions::parse(list),
    )
    .await
    .expect("the decision reads")
}

/// Each of the three states of the file's decision, against an empty list and against one naming
/// the file's extension, beside the executable bit: an explicit decision wins whatever the list
/// says, and a file on auto takes the list's answer.
#[tokio::test]
async fn the_file_decides_over_the_list_and_auto_defers_to_it() {
    with_state(|repository, state| async move {
        let executable = NodeFileMode::Executable.bits();
        let cases = [
            (
                "a.psd",
                AUTO,
                "",
                decided(false, UnmergeableSource::Neither),
            ),
            (
                "b.psd",
                AUTO,
                "psd",
                decided(true, UnmergeableSource::ExtensionList),
            ),
            (
                "c.psd",
                MERGEABLE,
                "",
                decided(false, UnmergeableSource::File),
            ),
            (
                "d.psd",
                MERGEABLE,
                "psd",
                decided(false, UnmergeableSource::File),
            ),
            (
                "e.txt",
                UNMERGEABLE,
                "",
                decided(true, UnmergeableSource::File),
            ),
            (
                "f.txt",
                UNMERGEABLE,
                "psd",
                decided(true, UnmergeableSource::File),
            ),
            (
                "g.txt",
                AUTO,
                "psd",
                decided(false, UnmergeableSource::Neither),
            ),
        ];
        for (name, flags, list, expected) in cases {
            for flags in [flags, flags | executable] {
                assert_eq!(
                    decide_added(&state, &repository, name, flags, list).await,
                    expected,
                    "{name} with {flags:#x} against {list:?}"
                );
            }
        }
    })
    .await;
}

/// `UnmergeableValue` without `UnmergeableSet` is no decision: the file defers to the list.
#[tokio::test]
async fn a_value_without_set_reads_as_auto() {
    with_state(|repository, state| async move {
        assert_eq!(
            decide_added(
                &state,
                &repository,
                "a.txt",
                NodeFileMode::UnmergeableValue.bits(),
                "psd"
            )
            .await,
            decided(false, UnmergeableSource::Neither)
        );
        assert_eq!(
            decide_added(
                &state,
                &repository,
                "b.psd",
                NodeFileMode::UnmergeableValue.bits(),
                "psd"
            )
            .await,
            decided(true, UnmergeableSource::ExtensionList)
        );
    })
    .await;
}

/// A directory named like an unmergeable file, its mode holding a decision, is not unmergeable:
/// only a file is.
#[tokio::test]
async fn only_a_file_is_unmergeable() {
    with_state(|repository, state| async move {
        let record = Node {
            mode: UNMERGEABLE,
            ..directory("d.psd")
        };
        let node = add(&state, &repository, ROOT_NODE, record, "d.psd").await;
        let answer = decide(
            &state,
            &repository,
            node,
            &record,
            &UnmergeableExtensions::parse("psd"),
        )
        .await
        .expect("the decision reads");
        assert_eq!(answer, decided(false, UnmergeableSource::Neither));
    })
    .await;
}

/// A node whose mode holds no decision, saved and read back as a stored revision tree, is decided
/// as auto: unmergeable where the list names its extension, and mergeable by neither source where
/// it does not.
#[tokio::test]
async fn a_node_written_without_a_decision_reads_back_on_auto() {
    with_state(|repository, state| async move {
        let listed = add(&state, &repository, ROOT_NODE, file("a.uasset"), "a.uasset").await;
        let other = add(&state, &repository, ROOT_NODE, file("b.txt"), "b.txt").await;
        let read_back = crate::state::reload(&state, &repository).await;
        let list = UnmergeableExtensions::parse("uasset");
        for (node, expected) in [
            (listed, decided(true, UnmergeableSource::ExtensionList)),
            (other, decided(false, UnmergeableSource::Neither)),
        ] {
            let record = read_back
                .node(repository.clone(), node)
                .await
                .expect("the node reads");
            assert_eq!(NodeFileMode::unmergeable(record.mode), None);
            assert_eq!(
                decide(&read_back, &repository, node, &record, &list)
                    .await
                    .expect("the decision reads"),
                expected
            );
        }
    })
    .await;
}

/// The name forms a list matches: each extension after a dot but a leading one, compared
/// without regard to case.
#[test]
fn a_name_matches_by_each_extension_it_has() {
    let list = UnmergeableExtensions::parse("gz,tar.bz2,gitignore,psd");
    for (name, expected) in [
        ("archive.tar.gz", true),
        ("ARCHIVE.TAR.GZ", true),
        ("archive.tar.bz2", true),
        ("archive.bz2", false),
        ("Layer.PSD", true),
        ("layer.psd.bak", false),
        (".gitignore", false),
        ("a.gitignore", true),
        (".psd", false),
        ("README", false),
        ("psd", false),
        ("trailing.", false),
    ] {
        assert_eq!(list.matches(name), expected, "{name}");
    }
}

/// Entries are trimmed of whitespace and one leading dot, compared without regard to case, and
/// an empty entry names nothing.
#[test]
fn the_list_ignores_spaces_empty_entries_and_a_leading_dot() {
    let list = UnmergeableExtensions::parse(" UAsset , ,.umap,,\tPsd\n, . ,");
    for name in ["a.uasset", "b.UMAP", "c.psd"] {
        assert!(list.matches(name), "{name}");
    }
    for name in ["d.txt", "e.", "f", "g. "] {
        assert!(!list.matches(name), "{name}");
    }
    assert_eq!(list, UnmergeableExtensions::parse("psd,umap,uasset"));
    for empty in ["", " ", ",", " , . ,"] {
        assert!(UnmergeableExtensions::parse(empty).is_empty(), "{empty:?}");
    }
}

/// Matching folds characters beyond ASCII to lowercase on both sides.
#[test]
fn the_list_folds_names_beyond_ascii() {
    let list = UnmergeableExtensions::parse("ÄSSET");
    assert!(list.matches("a.ässet"));
    assert!(list.matches("a.ÄSSET"));
    assert!(!list.matches("a.asset"));
}

/// The list a repository's metadata holds under its key, and an empty one where the key is
/// absent or empty.
#[test]
fn the_list_reads_from_repository_metadata() {
    let mut metadata = Metadata::new();
    assert!(
        UnmergeableExtensions::from_metadata(&metadata)
            .expect("absent reads")
            .is_empty()
    );
    metadata
        .set(
            repository::UNMERGEABLE.as_bytes(),
            b"",
            MetadataType::String,
        )
        .expect("the key sets");
    assert!(
        UnmergeableExtensions::from_metadata(&metadata)
            .expect("empty reads")
            .is_empty()
    );
    metadata
        .set(
            repository::UNMERGEABLE.as_bytes(),
            b"uasset,psd",
            MetadataType::String,
        )
        .expect("the key sets");
    assert_eq!(
        UnmergeableExtensions::from_metadata(&metadata).expect("the list reads"),
        UnmergeableExtensions::parse("psd,uasset")
    );
}

/// A value under the key that isn't UTF-8 text, as text that doesn't decode or as a value of
/// another type, is refused as an invalid argument.
#[test]
fn a_value_that_is_no_text_is_refused() {
    for (value, kind) in [
        (&b"\xff\xfe"[..], MetadataType::String),
        (&b"uasset"[..], MetadataType::Binary),
    ] {
        let mut metadata = Metadata::new();
        metadata
            .set(repository::UNMERGEABLE.as_bytes(), value, kind)
            .expect("the key sets");
        let read = UnmergeableExtensions::from_metadata(&metadata);
        assert!(
            read.as_ref()
                .is_err_and(|error| error.is_invalid_arguments()),
            "{value:?} as {kind:?}: {read:?}"
        );
    }
}

/// Counts the allocations and the State runtime-lock reads of deciding `node`.
async fn decision_cost(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    record: &Node,
    list: &UnmergeableExtensions,
) -> (u64, u64) {
    struct StopCounting;
    impl Drop for StopCounting {
        fn drop(&mut self) {
            lore_base::allocator::set_allocation_counting(false);
        }
    }
    let _stop = StopCounting;
    let _counting = read_counting::count(CountedRead::RuntimeLock);
    lore_base::allocator::set_allocation_counting(true);
    let reads = read_counting::thread_count(CountedRead::RuntimeLock);
    let allocations = lore_base::allocator::thread_allocation_count();
    decide(state, repository, node, record, list)
        .await
        .expect("the decision reads");
    (
        lore_base::allocator::thread_allocation_count() - allocations,
        read_counting::thread_count(CountedRead::RuntimeLock) - reads,
    )
}

/// Deciding costs the record alone for a file with an explicit decision or against an empty
/// list, and one name read for a file on auto against a list, the same for a file deep in the
/// tree as for one at its root, and allocates nothing.
#[tokio::test(flavor = "current_thread")]
async fn deciding_costs_at_most_one_name_read_whatever_the_depth() {
    with_state(|repository, state| async move {
        let shallow = file("shallow.psd");
        let shallow_id = add(&state, &repository, ROOT_NODE, shallow, "shallow.psd").await;
        let mut parent = ROOT_NODE;
        for level in 0..64 {
            let name = format!("level{level}");
            parent = add(&state, &repository, parent, directory(&name), &name).await;
        }
        let deep = file("deep.psd");
        let deep_id = add(&state, &repository, parent, deep, "deep.psd").await;
        let decided = file_with("decided.psd", UNMERGEABLE);
        let decided_id = add(&state, &repository, parent, decided, "decided.psd").await;
        let state = crate::state::reload(&state, &repository).await;
        let list = UnmergeableExtensions::parse("uasset,psd");
        let empty = UnmergeableExtensions::default();

        for (node, record) in [(deep_id, &deep), (shallow_id, &shallow)] {
            decide(&state, &repository, node, record, &list)
                .await
                .expect("the first decision loads the block");
        }

        let (allocations, deep_reads) =
            decision_cost(&state, &repository, deep_id, &deep, &list).await;
        assert_eq!(allocations, 0, "a decision allocates nothing");
        assert_eq!(
            decision_cost(&state, &repository, shallow_id, &shallow, &list).await,
            (0, deep_reads),
            "depth costs nothing"
        );
        assert!(deep_reads <= 1, "one name read at most, {deep_reads} taken");
        for (node, record, list) in [
            (deep_id, &deep, &empty),
            (decided_id, &decided, &list),
            (decided_id, &decided, &empty),
        ] {
            assert_eq!(
                decision_cost(&state, &repository, node, record, list).await,
                (0, 0),
                "the record alone decides"
            );
        }
    })
    .await;
}
