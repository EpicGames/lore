// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixtures build filesystem state directly; what these test is how the merge reads and writes it.
#![allow(clippy::disallowed_methods)]

mod text_tests;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::merge::*;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::util::path::RelativePath;

use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::setup_test_execution;

/// The three sides a merge reads, written under `root`.
fn sides(root: &std::path::Path, base: &str, mine: &str, theirs: &str) {
    std::fs::write(root.join("base"), base).expect("write base");
    std::fs::write(root.join("mine"), mine).expect("write mine");
    std::fs::write(root.join("theirs"), theirs).expect("write theirs");
}

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("relative path")
}

async fn os_operation(root: &std::path::Path) -> std::sync::Arc<InstanceWriteOperationImpl> {
    FilesystemProvider::begin_operation(&OsFilesystem::new(root))
        .await
        .expect("beginning an operation over the OS filesystem")
}

/// A stored merge reads each side up to its node's size, and refuses a side holding more.
#[tokio::test]
async fn a_stored_merge_refuses_a_side_larger_than_its_node() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) = crate::helper::test_store_create()
                .await
                .expect("Failed to create stores");
            let repository = std::sync::Arc::new(
                lore_revision::repository::RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ),
            );
            let content = bytes::Bytes::from("line\n".repeat(100));
            let address = lore_revision::immutable::write(
                repository.clone(),
                lore_base::types::Context::default(),
                content.clone(),
                lore_revision::immutable::write_options_from_repository(repository.clone()),
            )
            .await
            .expect("Failed to store a side");
            let node = |size: u64| lore_revision::node::Node {
                address,
                size,
                ..Default::default()
            };
            let (whole, short) = (node(content.len() as u64), node(content.len() as u64 - 1));

            let merged = merge3_stored(
                None,
                (&repository, &whole),
                (&repository, &whole),
                TextRules::Exact,
            )
            .await
            .expect("a merge of sides within their size reads");
            assert!(merged.is_some());

            let err = merge3_stored(
                None,
                (&repository, &whole),
                (&repository, &short),
                TextRules::Exact,
            )
            .await
            .expect_err("a side larger than its node fails");
            assert!(err.is_oversized(), "{err}");
        })
        .await;
}

/// A stored merge merges sides at the side limit, and leaves a file with a side whose node is over
/// it unmerged.
#[tokio::test]
async fn a_stored_merge_leaves_a_side_over_the_side_limit_unmerged() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) = crate::helper::test_store_create()
                .await
                .expect("Failed to create stores");
            let repository = std::sync::Arc::new(
                lore_revision::repository::RepositoryContext::new_null_context(
                    immutable_store,
                    mutable_store,
                    lore_revision::state::allow_all_repositories(),
                ),
            );
            let address = lore_revision::immutable::write(
                repository.clone(),
                lore_base::types::Context::default(),
                bytes::Bytes::from(format!(
                    "{}\n",
                    "a".repeat(TEXT_MERGE_MAX_SIDE_SIZE as usize - 1)
                )),
                lore_revision::immutable::write_options_from_repository(repository.clone()),
            )
            .await
            .expect("Failed to store a side");
            let node = |size: u64| lore_revision::node::Node {
                address,
                size,
                ..Default::default()
            };
            let (at, over) = (
                node(TEXT_MERGE_MAX_SIDE_SIZE),
                node(TEXT_MERGE_MAX_SIDE_SIZE + 1),
            );

            let merged = merge3_stored(
                Some((&repository, &at)),
                (&repository, &at),
                (&repository, &at),
                TextRules::Exact,
            )
            .await
            .expect("a merge of sides at the limit reads");
            assert!(merged.is_some());

            for (base, mine, theirs) in [(&over, &at, &at), (&at, &over, &at), (&at, &at, &over)] {
                let merged = merge3_stored(
                    Some((&repository, base)),
                    (&repository, mine),
                    (&repository, theirs),
                    TextRules::Exact,
                )
                .await
                .expect("a merge with a side over the limit is not an error");
                assert!(merged.is_none());
            }
        })
        .await;
}

#[tokio::test]
async fn a_merge_writes_its_result_at_the_path_the_operation_names() {
    let dir = lore_base::test_util::TempDir::new("lore-merge-test-");
    sides(dir.path(), "one\n", "one\ntwo\n", "one\n");
    let operation = os_operation(dir.path()).await;
    let token = RepositoryWriteToken::acquire(dir.path()).await;

    let conflicted = merge3_text_in_operation(
        &operation,
        &relative("base"),
        &relative("mine"),
        &relative("theirs"),
        &relative("result"),
        MergeTextMode::Write(&token),
    )
    .await
    .expect("the merge must run");

    assert!(!conflicted);
    assert_eq!(
        "one\ntwo\n",
        std::fs::read_to_string(dir.path().join("result")).expect("read the result")
    );
}

/// A conflict is an outcome rather than a failure, and the result carries the markers.
#[tokio::test]
async fn a_conflicting_merge_writes_the_marked_result() {
    let dir = lore_base::test_util::TempDir::new("lore-merge-test-");
    sides(dir.path(), "one\n", "mine\n", "theirs\n");
    let operation = os_operation(dir.path()).await;
    let token = RepositoryWriteToken::acquire(dir.path()).await;

    let conflicted = merge3_text_in_operation(
        &operation,
        &relative("base"),
        &relative("mine"),
        &relative("theirs"),
        &relative("result"),
        MergeTextMode::Write(&token),
    )
    .await
    .expect("the merge must run");

    assert!(conflicted);
    let result = std::fs::read_to_string(dir.path().join("result")).expect("read the result");
    assert!(result.contains("mine") && result.contains("theirs"));
}

/// A merge whose sides the provider cannot name reports the provider's error.
#[tokio::test]
async fn a_merge_of_sides_that_cannot_be_named_reports_the_error() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let filesystem = TestFilesystemProvider::failing_content_sources();
            let operation = filesystem.begin_operation().await.expect("an operation");

            let merged = merge3_text_in_operation(
                &operation,
                &relative("base"),
                &relative("mine"),
                &relative("theirs"),
                &relative("result"),
                MergeTextMode::DryRun,
            )
            .await;

            assert!(matches!(merged, Err(FsError::Internal(_))), "{merged:?}");
        })
        .await;
}

/// A dry run reports the conflict and leaves the result path alone.
#[tokio::test]
async fn a_dry_run_writes_nothing() {
    let dir = lore_base::test_util::TempDir::new("lore-merge-test-");
    sides(dir.path(), "one\n", "mine\n", "theirs\n");
    let operation = os_operation(dir.path()).await;

    let conflicted = merge3_text_in_operation(
        &operation,
        &relative("base"),
        &relative("mine"),
        &relative("theirs"),
        &relative("result"),
        MergeTextMode::DryRun,
    )
    .await
    .expect("the merge must run");

    assert!(conflicted);
    assert!(
        !dir.path().join("result").exists(),
        "nothing must be written"
    );
}

/// A side holding a byte that is not valid UTF-8 past the first 4 KiB is a conflict,
/// not a lossy merge: nothing is written, so the byte is never rewritten as U+FFFD.
#[tokio::test]
async fn a_merge_with_a_non_utf8_byte_past_the_first_4_kib_conflicts() {
    let dir = lore_base::test_util::TempDir::new("lore-merge-test-");
    let mut prefix = Vec::new();
    for i in 0..600 {
        prefix.extend_from_slice(format!("line {i}\n").as_bytes());
    }
    let mut base = prefix.clone();
    base.extend_from_slice(b"bad\xe9\nend\n");
    let mut mine = prefix.clone();
    mine.extend_from_slice(b"bad\xe9\nend\n");
    mine[0] = b'L'; // edit the first line only
    let mut theirs = prefix;
    theirs.extend_from_slice(b"bad\xe9\nEND\n");
    std::fs::write(dir.path().join("base"), &base).expect("write base");
    std::fs::write(dir.path().join("mine"), &mine).expect("write mine");
    std::fs::write(dir.path().join("theirs"), &theirs).expect("write theirs");
    let operation = os_operation(dir.path()).await;
    let token = RepositoryWriteToken::acquire(dir.path()).await;

    let conflicted = merge3_text_in_operation(
        &operation,
        &relative("base"),
        &relative("mine"),
        &relative("theirs"),
        &relative("result"),
        MergeTextMode::Write(&token),
    )
    .await
    .expect("the merge must run");

    assert!(conflicted);
    assert!(
        !dir.path().join("result").exists(),
        "nothing must be written"
    );
}

/// By the exact rules, text both sides edited on different lines merges as it is, a byte order
/// mark included.
#[test]
fn merge_sides_merges_text_as_it_is() {
    assert_eq!(
        merge_sides(
            "\u{feff}one\ntwo\nthree\n".as_bytes(),
            "\u{feff}mine\ntwo\nthree\n".as_bytes(),
            "\u{feff}one\ntwo\ntheirs\n".as_bytes(),
            TextRules::Exact
        ),
        Some(Ok("\u{feff}mine\ntwo\ntheirs\n".to_string()))
    );
}

/// By the exact rules, a side that is not UTF-8 text merges to nothing, by the lossy rules
/// auto-resolve has always used it merges, and text both sides edited on one line is marked.
#[test]
fn merge_sides_merges_text_that_is_not_utf8_by_the_lossy_rules_alone() {
    let sides: [&[u8]; 3] = [b"one\n\xc3", b"mine\n\xc3", b"one\n\xc3"];
    assert_eq!(
        merge_sides(sides[0], sides[1], sides[2], TextRules::Exact),
        None
    );
    assert_eq!(
        merge_sides(sides[0], sides[1], sides[2], TextRules::Lossy),
        Some(Ok("mine\n\u{fffd}".to_string()))
    );
    assert_eq!(
        merge_sides(b"one\n", b"mine\n", b"theirs\n", TextRules::Exact),
        Some(Err(
            "<<<<<<< ours\nmine\n||||||| original\none\n=======\ntheirs\n>>>>>>> theirs\n"
                .to_string()
        ))
    );
}
