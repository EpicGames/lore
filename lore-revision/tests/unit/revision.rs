// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_revision::change::FileAction;
use lore_revision::change::Flags;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::lore::BranchId;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::node::NodeFlags;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::NodeMapping;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::state::stream::ChangeStream;
use lore_revision::util::path::RelativePath;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_place;

// The children whose tests are in `unit_revision_merge` are declared by that binary's root.
mod case_rename;
mod diff;
mod file_id_churn;
mod file_unmergeable;
mod held_before_replacement;
mod history;
mod info;
/// The instance the tests of this module, of its children and of other modules drive, each binary
/// that declares it using a part of it.
#[allow(dead_code)]
pub(crate) mod instance;
mod last_merged;
mod merge_base;
mod merge_local_work;
mod moved_out;
mod remote_comparison;
mod renumbered_commit;
mod renumbered_history;
mod replaced_mounts;
mod resolve;
mod specifier_tests;
mod stale_directory;
mod sync;
mod sync_hold;
mod sync_links;

/// The fixture of `merge_deletions`, whose tests are in another binary, that tests here share.
#[allow(dead_code, unused_imports)]
mod merge_deletions {
    mod fixture;
    pub(in crate::revision) use fixture::*;
}

use lore_revision::revision::*;

fn path(text: &str) -> RelativePath {
    RelativePath::new_from_initial_path(text).expect("valid path")
}

/// A path compared with another path respelled at some of its names orders as it orders against
/// the respelled path built in full, where a name keeps its length and where it changes it, where
/// the two differ inside a name or after it, and where one is a prefix of the other.
#[test]
fn a_path_orders_against_a_respelled_path_as_against_the_built_one() {
    let spelled = "Dir/\u{212A}/Sub/c.txt";
    let kelvin = spelled.find('\u{212A}').expect("the Kelvin sign");
    let sub = spelled.find("Sub").expect("the inner directory");
    for names in [
        vec![],
        vec![(0, 3, "dir")],
        vec![(kelvin, kelvin + 3, "k")],
        vec![
            (0, 3, "DIR"),
            (kelvin, kelvin + 3, "K"),
            (sub, sub + 3, "sub"),
        ],
    ] {
        let mut built = String::new();
        let mut copied = 0;
        for &(start, end, name) in &names {
            built.push_str(&spelled[copied..start]);
            built.push_str(name);
            copied = end;
        }
        built.push_str(&spelled[copied..]);
        let candidates = [
            "",
            "D",
            "Dir",
            "dir/",
            built.as_str(),
            &built[..built.len() - 1],
            &format!("{built}x"),
            &format!("{built}/d.txt"),
            &built.replace("c.txt", "b.txt"),
            &built.replace("c.txt", "d.txt"),
            "Dir/\u{212A}/Sub",
            "dir/k/sub/c.txt",
            "DIR/K/sub/c.txt",
            "Dir/\u{212A}/Sub/c.txt",
            "\u{212A}",
        ];
        for candidate in candidates {
            assert_eq!(
                cmp_respelled(candidate, spelled, &names),
                candidate.cmp(built.as_str()),
                "{candidate:?} against {built:?}"
            );
        }
    }
}

#[test]
fn is_below_accepts_only_paths_inside_the_mount() {
    assert!(is_below(&path("shared"), &path("shared/a.txt")));
    assert!(is_below(&path("shared"), &path("shared/deep/a.txt")));
    assert!(!is_below(&path("shared"), &path("shared")));
    assert!(!is_below(&path("shared"), &path("shared-other/a.txt")));
    assert!(!is_below(&path("shared"), &path("root.txt")));
}

#[test]
fn push_unique_path_holds_one_entry_per_path() {
    let mut paths = Vec::new();
    push_unique_path(&mut paths, &path("shared"));
    push_unique_path(&mut paths, &path("shared"));
    push_unique_path(&mut paths, &path("other"));
    assert_eq!(paths.len(), 2);
}

#[test]
fn every_reserved_key_is_read_from_the_value_its_writer_stored() {
    let mut metadata = Metadata::new();
    metadata.set_string(metadata::MESSAGE, "a message").unwrap();
    metadata.set_timestamp(1_758_585_600_000).unwrap();
    metadata.set_branch(BranchId::from([9; 16])).unwrap();
    metadata.set_string(metadata::CREATED_BY, "ada").unwrap();
    metadata
        .set_string(metadata::COMMITTED_BY, "committer")
        .unwrap();
    metadata
        .set_string(metadata::REVIEWED_BY, "reviewer")
        .unwrap();
    metadata.set_string(metadata::MERGED_BY, "merger").unwrap();
    metadata
        .set_string(metadata::P4_CHANGELIST, "12345")
        .unwrap();
    metadata
        .set_hash(metadata::CHERRY_PICKED_FROM, Hash::from([1; 32]))
        .unwrap();
    metadata
        .set_hash(metadata::REVERTED_FROM, Hash::from([2; 32]))
        .unwrap();
    metadata
        .set_string(metadata::CHANGE_REQUEST, "CR-4242")
        .unwrap();

    let read = RevisionMetadata::from_metadata(metadata);

    assert_eq!(read.message, "a message");
    assert_eq!(read.timestamp, 1_758_585_600_000);
    assert_eq!(read.branch, BranchId::from([9; 16]));
    assert_eq!(read.created_by.as_deref(), Some("ada"));
    assert_eq!(read.committed_by.as_deref(), Some("committer"));
    assert_eq!(read.reviewed_by.as_deref(), Some("reviewer"));
    assert_eq!(read.merged_by.as_deref(), Some("merger"));
    assert_eq!(read.p4_changelist.as_deref(), Some("12345"));
    assert_eq!(read.cherry_picked_from, Some(Hash::from([1; 32])));
    assert_eq!(read.reverted_from, Some(Hash::from([2; 32])));
    assert_eq!(read.change_request.as_deref(), Some("CR-4242"));
}

/// A value is read for what the entry says it is, not for how wide it
/// happens to be. Eight bytes of text is not a timestamp, thirty-two bytes
/// of text is not an origin hash, and reading either as one would report a
/// number or a revision nobody wrote.
#[test]
fn a_reserved_key_stored_under_another_type_is_not_read() {
    let mut metadata = Metadata::new();
    metadata
        .set_string(metadata::TIMESTAMP, "12345678")
        .unwrap();
    metadata
        .set_string(metadata::CHERRY_PICKED_FROM, &"c".repeat(32))
        .unwrap();
    metadata
        .set_binary(metadata::CREATED_BY, &[0xff, 0xfe, 0x00])
        .unwrap();

    let read = RevisionMetadata::from_metadata(metadata);

    assert_eq!(read.timestamp, 0);
    assert_eq!(read.cherry_picked_from, None);
    assert_eq!(read.created_by, None);
}

/// The zero hash names no revision, so an origin holding it is absent rather
/// than a revision a restart could read.
#[test]
fn a_zero_origin_is_absent() {
    let mut metadata = Metadata::new();
    metadata
        .set_hash(metadata::CHERRY_PICKED_FROM, Hash::default())
        .unwrap();
    metadata
        .set_hash(metadata::REVERTED_FROM, Hash::default())
        .unwrap();

    let read = RevisionMetadata::from_metadata(metadata);

    assert_eq!(read.cherry_picked_from, None);
    assert_eq!(read.reverted_from, None);
}

/// The target's walk holds each change only until the join takes it, so while it joins a change
/// it holds less than another change beside the join and what the join builds.
#[tokio::test]
async fn the_target_walk_holds_no_change_beside_the_join() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let state = State::new();
            let side = NodeChangeState {
                mapping: NodeMapping::root(repository.clone(), state.clone()),
                observed: None,
                flags: NodeFlags::NoFlags,
                address: Address::default(),
                mode: 0,
            };
            let change = NodeChange {
                action: FileAction::Keep,
                flags: Flags::None,
                from: side.clone(),
                to: side,
            };
            let (mut target_mounts, mut conflicting_mounts) = (Vec::new(), Vec::new());

            let walk = join_target_walk(
                ChangeStream::<()>::nothing(),
                &[],
                &[],
                &mut target_mounts,
                &mut conflicting_mounts,
                (&state, &state),
                (&repository, None),
                false,
                LinkSettlement::Tree,
            );
            let mut joined = Joined::new(0, LinkSettlement::Tree);
            let join = joined.join(&[], change, Err(0), false);

            assert!(
                size_of_val(&walk)
                    < size_of_val(&join) + size_of::<Joined>() + size_of::<NodeChange>(),
                "the walk holds {} bytes beside a join of {}",
                size_of_val(&walk),
                size_of_val(&join)
            );
        })
        .await;
}

/// The join of the halves a 3-way diff set aside holds each half only until the join takes it, so
/// while it joins a half it holds less than another half beside the join.
#[tokio::test]
async fn the_join_of_the_halves_set_aside_holds_no_half_beside_the_join() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository = Arc::new(RepositoryContext::new_null_context(
            immutable_store,
            mutable_store,
            allow_all_repositories(),
        ));
        let state = State::new();
        let side = NodeChangeState {
            mapping: NodeMapping::root(repository.clone(), state.clone()),
            observed: None,
            flags: NodeFlags::NoFlags,
            address: Address::default(),
            mode: 0,
        };
        let change = NodeChange {
            action: FileAction::Keep,
            flags: Flags::None,
            from: side.clone(),
            to: side,
        };

        let mut set_aside = Joined::new(0, LinkSettlement::Tree);
        let halves = join_set_aside(
            &mut set_aside,
            &[],
            (&repository, None),
            (&state, &state),
            false,
        );
        let mut joined = Joined::new(0, LinkSettlement::Tree);
        let join = joined.join(&[], change, Err(0), false);

        assert!(
            size_of_val(&halves) < size_of_val(&join) + size_of::<NodeChange>(),
            "the join of the halves holds {} bytes beside a join of {}",
            size_of_val(&halves),
            size_of_val(&join)
        );
    }))
    .await;
}

/// A change standing at `at`, which is all [`conflicting_replacements`] reads of one.
fn change_at(repository: &Arc<RepositoryContext>, state: &Arc<State>, at: &str) -> NodeChange {
    let side = NodeChangeState {
        mapping: NodeMapping {
            path: path(at),
            ..NodeMapping::root(repository.clone(), state.clone())
        },
        observed: None,
        flags: NodeFlags::File,
        address: Address::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Keep,
        flags: Flags::None,
        from: side.clone(),
        to: side,
    }
}

#[tokio::test]
async fn a_file_replaced_by_a_directory_conflicts_only_with_a_change_there_or_below() {
    use lore_revision::interface::LoreNodeType;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let state = State::new();
            let at = |text: &str| change_at(&repository, &state, text);
            let to_directory = [(path("thing"), LoreNodeType::Directory)];
            let to_file = [(path("thing"), LoreNodeType::File)];

            // Nothing the other side changed stands at or below the replacement.
            let beside = [at("thing-other"), at("thingy/a.txt"), at("root.txt")];
            assert!(
                conflicting_replacements(
                    [(&to_directory, &[], &beside), (&[], &to_directory, &[])],
                    &[],
                )
                .is_empty()
            );

            // The other side edited the file the replacement removes.
            assert_eq!(
                conflicting_replacements(
                    [(&to_directory, &[], &[]), (&[], &to_directory, &[])],
                    &[(at("thing"), at("thing"))],
                ),
                vec![path("thing")]
            );

            // The other side left a change below the directory a file replaced.
            assert_eq!(
                conflicting_replacements(
                    [(&[], &to_file, &[]), (&to_file, &[], &[at("thing/a.txt")])],
                    &[],
                ),
                vec![path("thing")]
            );

            // Both sides replaced the file with a directory, which merges below it path by path.
            assert!(
                conflicting_replacements(
                    [
                        (&to_directory, &to_directory, &[at("thing/b.txt")]),
                        (&to_directory, &to_directory, &[at("thing/a.txt")]),
                    ],
                    &[],
                )
                .is_empty()
            );
        })
        .await;
}

#[tokio::test]
async fn nodes_of_different_types_added_at_one_path_conflict_there() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let state = State::new();
            let added = |flags: NodeFlags| {
                let mut change = change_at(&repository, &state, "thing");
                change.action = FileAction::Add;
                change.to.mapping.node = 1;
                change.to.flags = flags;
                change
            };
            let types = [NodeFlags::File, NodeFlags::NoFlags, NodeFlags::Link];
            for source in types {
                for target in types.into_iter().filter(|target| *target != source) {
                    assert_eq!(
                        conflicting_replacements(
                            [(&[], &[], &[]), (&[], &[], &[])],
                            &[(added(source), added(target))],
                        ),
                        vec![path("thing")],
                        "{source:?} against {target:?}"
                    );
                }
            }
        })
        .await;
}
