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
use lore_revision::filter::FilterMode;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::NodeMapping;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::state::stream::ChangeStream;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_memory;
use crate::helper::in_memory::Linked;
use crate::helper::in_place;
use crate::helper::node_at;

// The children whose tests are in `unit_revision_merge` are declared by that binary's root.
mod case_rename;
mod caught_up;
mod diff;
mod diverged_history;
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
mod last_modified;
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

/// The fixture of `fast_forward_merge`, whose tests are in another binary, that tests here share.
#[allow(dead_code, unused_imports)]
mod fast_forward_merge {
    mod fixture;
    pub(in crate::revision) use fixture::*;
}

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
                None,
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

/// The scope of a target walk that runs unscoped keeps a target change at or below a path the
/// source changed or moved a file from, in any case, and a directory or a link above one, and
/// drops a file above one, a change beside them, at a path that only shares a prefix with one, and
/// at a path only a change below a link names. Its paths are sorted only once a change stands at
/// no source change's path.
#[tokio::test]
async fn an_unscoped_target_walk_keeps_the_changes_a_walk_scoped_to_the_source_reports() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository = Arc::new(RepositoryContext::new_null_context(
            immutable_store.clone(),
            mutable_store.clone(),
            allow_all_repositories(),
        ));
        let mut linked = RepositoryContext::new_null_context(
            immutable_store,
            mutable_store,
            allow_all_repositories(),
        );
        linked.id = RepositoryId::from(uuid::Uuid::now_v7());
        let linked = Arc::new(linked);
        let state = State::new();
        let at = |text: &str, flags: NodeFlags| {
            let mut change = change_at(&repository, &state, text);
            change.from.flags = flags;
            change.to.flags = flags;
            change
        };
        let mut moved = at("Moved/to.txt", NodeFlags::File);
        moved.action = FileAction::Move;
        moved.from.mapping.path = path("Old/from.txt");
        let source_changes = [
            at("Dir/a.txt", NodeFlags::File),
            change_at(&linked, &state, "Link/inner.txt"),
            moved,
        ];
        let mut scope = SourceScope::new(&source_changes, repository.id);
        let index = |change: &NodeChange| {
            source_changes
                .binary_search_by(|source| source.path().as_str().cmp(change.path().as_str()))
        };

        let kept = at("Dir/a.txt", NodeFlags::File);
        assert!(scope.reports(&kept, index(&kept)));
        assert!(
            scope.sorted.is_none(),
            "a change at a source path sorts no scope"
        );

        let (file, directory, link) = (NodeFlags::File, NodeFlags::NoFlags, NodeFlags::Link);
        for (kept, flags) in [
            ("Dir", directory),
            ("Dir", link),
            ("Dir/a.txt/below.txt", file),
            ("DIR/A.TXT", file),
            ("Moved", directory),
            ("Old/from.txt", file),
            ("old", directory),
            ("Old/from.txt/below.txt", file),
        ] {
            let change = at(kept, flags);
            assert!(
                scope.reports(&change, index(&change)),
                "{kept} ({flags:?}) is kept"
            );
        }
        for (dropped, flags) in [
            ("Dir", file),
            ("old", file),
            ("Dir/b.txt", file),
            ("Dir-x/a.txt", file),
            ("Dir/a.txt-x", file),
            ("Link/inner.txt", file),
            ("Link", directory),
            ("Other", directory),
        ] {
            let change = at(dropped, flags);
            assert!(
                !scope.reports(&change, index(&change)),
                "{dropped} ({flags:?}) is dropped"
            );
        }
    }))
    .await;
}

/// Changes the content of the file at `path` of `state` to `content`, keeping its file ID.
async fn edit(repository: &Arc<RepositoryContext>, state: &State, path: &str, content: u64) {
    let node = node_at(repository, state, path).await;
    let context = state
        .node(repository.clone(), node)
        .await
        .expect("Failed to read a node")
        .address
        .context;
    let address = Address {
        hash: Hash::from_u64(content),
        context,
    };
    in_memory::modify(state, repository, node, address, NodeFlags::StagedModify).await;
}

/// Deletes the node at `path` of `state`.
async fn delete(repository: &Arc<RepositoryContext>, state: &State, path: &str) {
    let node = node_at(repository, state, path).await;
    state
        .node_delete(repository.clone(), node)
        .await
        .expect("Failed to delete a node");
}

/// Moves the node at `path` of `state` to `name` below the directory `parent`.
async fn move_to(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
    parent: NodeID,
    name: &str,
) {
    let node = node_at(repository, state, path).await;
    let permit = state
        .moves_permit()
        .await
        .expect("Failed to take the permit");
    state
        .node_move_staged(
            repository.clone(),
            node,
            parent,
            (name, hash_string(name)),
            &permit,
            false,
        )
        .await
        .expect("Failed to move a node");
}

/// Puts a link to the revision `pin` of `linked` as `name` below the directory `parent` of
/// `state`, in place of the node there.
async fn link_in(
    repository: &Arc<RepositoryContext>,
    state: &State,
    parent: NodeID,
    name: &str,
    (linked, pin): (RepositoryId, Hash),
) {
    let held = state
        .find_subnode(repository.clone(), parent, hash_string(name))
        .await
        .expect("Failed to find a node");
    state
        .node_delete(repository.clone(), held)
        .await
        .expect("Failed to delete a node");
    let link = in_memory::link_node(name, linked, pin);
    in_memory::add(state, repository.clone(), parent, link, name).await;
}

/// A revision of `repository` on `base`, made by `change` on the base's state.
async fn commit_on(
    repository: &Arc<RepositoryContext>,
    base: Hash,
    change: impl AsyncFnOnce(&Arc<State>),
) -> Hash {
    let state = in_memory::revision_state(repository, base).await;
    change(&state).await;
    in_memory::commit(repository, &state, base, in_memory::branch_id()).await
}

/// What [`join_target_walk`] answers, each change as its action, path and the path it comes from,
/// sorted.
#[derive(Debug, PartialEq)]
struct JoinedPaths {
    changes: Vec<String>,
    conflicts: Vec<String>,
    target_changes: Vec<String>,
    target_moves: Vec<String>,
    target_replacements: Vec<String>,
    source_consumed: Vec<bool>,
    target_mounts: Vec<String>,
}

/// [`join_target_walk`] of `source_changes` and the diff of `base` against `target` that `context`
/// walks, as the 3-way diff of `repository` spawns it, with `scope`.
async fn join_walk(
    repository: &Arc<RepositoryContext>,
    context: Arc<RepositoryContext>,
    (base, target): (&Arc<State>, &Arc<State>),
    source_changes: &[NodeChange],
    scope: Option<&mut SourceScope<'_>>,
) -> JoinedPaths {
    let walk = {
        let (base, target) = (base.clone(), target.clone());
        ChangeStream::spawn(async move |changes| {
            lore_revision::state::diff(
                context.clone(),
                base,
                context,
                target,
                None,
                None,
                &changes,
                FilterMode::View,
            )
            .await
        })
    };
    let (mut target_mounts, mut conflicting_mounts) = (Vec::new(), Vec::new());
    let joined = join_target_walk(
        walk,
        source_changes,
        scope,
        &[],
        &mut target_mounts,
        &mut conflicting_mounts,
        (base, target),
        (repository, None),
        true,
        LinkSettlement::Tree,
    )
    .await
    .expect("Failed to join the target's walk");
    let describe = |change: &NodeChange| {
        format!(
            "{:?} {} from {}",
            change.action,
            change.path(),
            change.from.mapping.path
        )
    };
    let sorted = |mut described: Vec<String>| {
        described.sort();
        described
    };
    JoinedPaths {
        changes: sorted(joined.changes.iter().map(describe).collect()),
        conflicts: sorted(
            joined
                .conflicts
                .iter()
                .map(|(source, target)| format!("{} | {}", describe(source), describe(target)))
                .collect(),
        ),
        target_changes: sorted(joined.target_changes.iter().map(describe).collect()),
        target_moves: sorted(joined.target_moves.iter().map(describe).collect()),
        target_replacements: sorted(
            joined
                .target_replacements
                .iter()
                .map(|(path, to_type)| format!("{path} to {to_type:?}"))
                .collect(),
        ),
        source_consumed: joined.source_consumed,
        target_mounts: sorted(target_mounts.iter().map(ToString::to_string).collect()),
    }
}

/// The target's walk run unscoped, with the scope of the source's changes, joins to what the walk
/// scoped to the source's paths joins to: for a file the target edited beside a file the source
/// edited, a file both edited, a directory above a file the source deleted that the target
/// replaced with a file, a directory the source deleted below which the target added a file, a
/// directory the target renamed above a file the source edited, a file the target edited in a
/// directory nothing of the source touches, a file the source moved to another directory that the
/// target replaced with a directory holding a file, beside a file the target edited, a link the
/// source deleted and one it pinned again, both of which the target pinned again, beside a file the
/// target edited, and a directory below which the source edited a file that the target replaced
/// with a link. Without the scope, the unscoped walk joins to more.
#[tokio::test]
async fn an_unscoped_target_walk_with_the_source_scope_joins_as_the_scoped_walk() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository = in_memory::repository(immutable_store, mutable_store);
        let base_state = State::new();
        for (directory, names) in [
            ("Beside", &["a.txt", "b.txt"][..]),
            ("Both", &["a.txt"]),
            ("Replaced", &["a.txt", "b.txt"]),
            ("Deleted", &["a.txt"]),
            ("Renamed", &["a.txt"]),
            ("Untouched", &["a.txt"]),
            ("From", &["a.txt", "b.txt"]),
            ("To", &["c.txt"]),
            ("Vendor", &["a.txt", "b.txt"]),
            ("Mounts", &["beside.txt"]),
        ] {
            let parent = in_memory::add(
                &base_state,
                repository.clone(),
                ROOT_NODE,
                in_memory::directory(directory),
                directory,
            )
            .await;
            for name in names {
                in_memory::add(
                    &base_state,
                    repository.clone(),
                    parent,
                    in_memory::file(name),
                    name,
                )
                .await;
            }
        }
        let linked = RepositoryId::from(uuid::Uuid::now_v7());
        let mut pins = Vec::new();
        for inner in [b"first", b"again", b"other"] {
            let entries = [
                ("inner.txt", Linked::File(inner)),
                ("other.txt", Linked::File(b"other")),
            ];
            pins.push(in_memory::linked_revision_storing(&repository, linked, &entries).await);
        }
        let vendored = in_memory::linked_revision_storing(
            &repository,
            linked,
            &[("a.txt", Linked::File(b"a")), ("b.txt", Linked::File(b"b"))],
        )
        .await;
        let mounts = node_at(&repository, &base_state, "Mounts").await;
        for name in ["At", "Inside"] {
            let link = in_memory::link_node(name, linked, pins[0]);
            in_memory::add(&base_state, repository.clone(), mounts, link, name).await;
        }
        let base = in_memory::commit(
            &repository,
            &base_state,
            Hash::default(),
            in_memory::branch_id(),
        )
        .await;
        let source = commit_on(&repository, base, async |state| {
            edit(&repository, state, "Beside/a.txt", 0x77).await;
            edit(&repository, state, "Both/a.txt", 0x77).await;
            edit(&repository, state, "Renamed/a.txt", 0x77).await;
            delete(&repository, state, "Replaced/a.txt").await;
            delete(&repository, state, "Deleted").await;
            let to = node_at(&repository, state, "To").await;
            move_to(&repository, state, "From/a.txt", to, "a.txt").await;
            delete(&repository, state, "Mounts/At").await;
            let mounts = node_at(&repository, state, "Mounts").await;
            link_in(&repository, state, mounts, "Inside", (linked, pins[2])).await;
            edit(&repository, state, "Vendor/a.txt", 0x77).await;
        })
        .await;
        let target = commit_on(&repository, base, async |state| {
            edit(&repository, state, "Beside/b.txt", 0x78).await;
            edit(&repository, state, "Both/a.txt", 0x78).await;
            edit(&repository, state, "Untouched/a.txt", 0x78).await;
            delete(&repository, state, "Replaced").await;
            let file = in_memory::file("Replaced");
            in_memory::add(state, repository.clone(), ROOT_NODE, file, "Replaced").await;
            let deleted = node_at(&repository, state, "Deleted").await;
            let file = in_memory::file("new.txt");
            in_memory::add(state, repository.clone(), deleted, file, "new.txt").await;
            move_to(&repository, state, "Renamed", ROOT_NODE, "Moved").await;
            delete(&repository, state, "From/a.txt").await;
            let from = node_at(&repository, state, "From").await;
            let directory = in_memory::directory("a.txt");
            let replaced =
                in_memory::add(state, repository.clone(), from, directory, "a.txt").await;
            let file = in_memory::file("below.txt");
            in_memory::add(state, repository.clone(), replaced, file, "below.txt").await;
            edit(&repository, state, "From/b.txt", 0x78).await;
            let mounts = node_at(&repository, state, "Mounts").await;
            for name in ["At", "Inside"] {
                link_in(&repository, state, mounts, name, (linked, pins[1])).await;
            }
            edit(&repository, state, "Mounts/beside.txt", 0x78).await;
            link_in(&repository, state, ROOT_NODE, "Vendor", (linked, vendored)).await;
        })
        .await;
        let (base, source, target) = (
            in_memory::revision_state(&repository, base).await,
            in_memory::revision_state(&repository, source).await,
            in_memory::revision_state(&repository, target).await,
        );
        let source_changes = lore_revision::state::diff_collect(
            repository.clone(),
            base.clone(),
            repository.clone(),
            source,
            None,
            FilterMode::View,
        )
        .await
        .expect("Failed to diff the source");

        let scoped = Arc::new(
            repository.to_filter_context(Arc::new(filter_from_source_changes(
                &source_changes,
                repository.id,
            ))),
        );
        let scoped = join_walk(&repository, scoped, (&base, &target), &source_changes, None).await;
        let unscoped = Arc::new(repository.to_filter_context(repository.filter.clone()));
        let mut scope = SourceScope::new(&source_changes, repository.id);
        let kept = join_walk(
            &repository,
            unscoped.clone(),
            (&base, &target),
            &source_changes,
            Some(&mut scope),
        )
        .await;
        let all = join_walk(
            &repository,
            unscoped,
            (&base, &target),
            &source_changes,
            None,
        )
        .await;

        assert_eq!(kept, scoped, "the unscoped walk with the scope");
        assert_ne!(all, scoped, "the unscoped walk without the scope");
        assert!(
            !scoped.conflicts.is_empty(),
            "the edits of Both/a.txt conflict"
        );
        for below in ["Add From/a.txt/below.txt ", "Keep Mounts/At/inner.txt "] {
            assert!(
                scoped
                    .target_changes
                    .iter()
                    .any(|change| change.starts_with(below)),
                "{below}joins"
            );
        }
    }))
    .await;
}
