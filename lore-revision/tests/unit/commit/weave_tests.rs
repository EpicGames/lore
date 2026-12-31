// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::error::NothingStaged;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::commit::CommitError;
use lore_revision::commit::READS_IN_FLIGHT;
use lore_revision::commit::read_in_order;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::ChangedFiles;
use lore_revision::state::Content;
use lore_revision::state::Mark;
use lore_revision::state::NodeMapping;
use lore_revision::state::Rewrite;
use lore_revision::state::State;

use super::cancel_tests::assert_weave_stops_at_each_check;
use crate::helper::in_memory;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::modify;
use crate::helper::in_memory::revision_state;
use crate::helper::in_memory::weave_as_divergent_merge;
use crate::helper::in_memory::weave_as_divergent_merge_changing;
use crate::helper::in_place;
use crate::helper::node_history;
use crate::helper::setup_test_execution;
use crate::helper::test_store_create;
use crate::paged_remote::counted_stores_over;

/// The revision and the node in it that the first-parent history of `node_id` names.
async fn first_parent_history(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node_id: NodeID,
) -> (Hash, NodeID) {
    node_history(repository, state, node_id, 0).await
}

/// The reads made in order run several at a time, no more than their bound, though the first ends
/// last, and are answered in order. Once an answer breaks, or a read fails, while later reads run,
/// none is started, those in flight end, and no other answer is taken.
#[tokio::test]
async fn reads_in_order_are_bounded_and_end_before_the_first_failure_is_answered() {
    in_place(LORE_CONTEXT.scope(setup_test_execution(), async {
        let count = 3 * READS_IN_FLIGHT;
        for (ends_at, fails) in [(None, false), (Some(1), false), (Some(1), true)] {
            let (started, ended, most) = <(AtomicUsize, AtomicUsize, AtomicUsize)>::default();
            let read = async |item: usize| {
                let running = started.fetch_add(1, Ordering::Relaxed) + 1;
                most.fetch_max(running - ended.load(Ordering::Relaxed), Ordering::Relaxed);
                let steps = if ends_at.is_none() {
                    READS_IN_FLIGHT.saturating_sub(item)
                } else {
                    item
                };
                for _ in 0..=steps {
                    tokio::task::yield_now().await;
                }
                ended.fetch_add(1, Ordering::Relaxed);
                if fails && ends_at == Some(item) {
                    Err(CommitError::from(NothingStaged))
                } else {
                    Ok(item)
                }
            };
            let mut taken = Vec::new();
            let outcome = read_in_order((0..count).collect(), read, |item| {
                taken.push(item);
                if ends_at == Some(item) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .await;
            assert_eq!(
                outcome.is_err_and(|error| error.is_nothing_staged()),
                fails,
                "{ends_at:?}"
            );
            let answered = ends_at.map_or(count, |last| last + usize::from(!fails));
            assert_eq!(taken, (0..answered).collect::<Vec<_>>(), "{ends_at:?}");
            assert_eq!(most.into_inner(), READS_IN_FLIGHT);
            let started = started.into_inner();
            assert_eq!(ended.into_inner(), started, "no read is left in flight");
            assert_eq!(started < count, ends_at.is_some(), "{ends_at:?}");
        }
    }))
    .await;
}

/// The weave of a merge of divergent history reads each file metadata block of the remote latest at
/// most twice, and each of the merged tree at most three times, however many nodes in it take the
/// remote's history and whatever the merge did to them. Here one block holds 300 directories the
/// merge leaves as the remote holds them, below a directory in a block the two trees share, so that
/// each is looked for in the remote latest. The local latest changed a file in that block, and the
/// merge adds a file there, to another directory of the block.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_reads_each_block_a_few_times() {
    const DIRECTORIES: usize = 300;
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let (stores, counting) = counted_stores_over(immutable, mutable);
        let repository = in_memory::repository(stores.immutable.clone(), stores.mutable.clone());
        let main = branch_id();
        let state = State::new();
        let files = async |state: &Arc<State>, prefix: &str, count: usize| {
            let mut added = Vec::with_capacity(count);
            for index in 0..count {
                let name = format!("{prefix}{index}.txt");
                let node = file(&name);
                let node_id = add(state, repository.clone(), ROOT_NODE, node, &name).await;
                added.push((node_id, node.address.context));
            }
            added
        };
        let first = files(&state, "first", BLOCK_NODE_COUNT - 1).await;
        let quiet = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("quiet"),
            "quiet",
        )
        .await;
        files(&state, "second", BLOCK_NODE_COUNT - 1).await;
        for index in 0..DIRECTORIES {
            let name = format!("directory{index}");
            add(&state, repository.clone(), quiet, directory(&name), &name).await;
        }
        let filled = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("filled"),
            "filled",
        )
        .await;
        let last = files(&state, "third", 1).await;
        let base = commit(&repository, &state, Hash::default(), main).await;

        let added = file("added.txt");
        let filling = async |parent: Hash| {
            let state = revision_state(&repository, parent).await;
            let node = add(&state, repository.clone(), filled, added, "added.txt").await;
            (state, node)
        };
        let (remote, _) = filling(base).await;
        let remote_added = commit(&repository, &remote, base, branch_id()).await;
        let remote_latest = edit(&repository, remote_added, &first[..1], 1).await;
        let local_latest = edit(&repository, base, &last, 2).await;
        let (merged, added) = filling(local_latest).await;
        let (edited, context) = first[0];
        let content = Address {
            hash: Hash::from_u64(1),
            context,
        };
        modify(
            &merged,
            &repository,
            edited,
            content,
            NodeFlags::StagedModify,
        )
        .await;
        let merged = commit(&repository, &merged, local_latest, branch_id()).await;
        let filled_block = NodeBlock::index(filled);
        assert_eq!(NodeBlock::index(added), filled_block);
        assert_eq!(NodeBlock::index(last[0].0), filled_block);

        let mut blocks = Vec::new();
        for revision in [remote_latest, merged] {
            let (_, file_metadata) = revision_state(&repository, revision)
                .await
                .block_address_lists(repository.clone())
                .await
                .expect("reading the block address lists");
            blocks.push(file_metadata.as_type_slice::<Hash>().to_vec());
        }
        let shared = NodeBlock::index(quiet);
        assert_eq!(blocks[0][shared], blocks[1][shared]);
        assert_ne!(filled_block, shared);
        for &block in blocks.iter().flatten() {
            counting.count_reads_of(block);
        }

        let merging = [added, filled, edited];
        let parents = (remote_latest, local_latest);
        weave_as_divergent_merge_changing(&repository, merged, parents, &merging).await;
        for (blocks, most) in blocks.into_iter().zip([2, 3]) {
            for block in blocks {
                let reads = counting.reads_of(block);
                assert!(reads <= most, "{block} was read {reads} times");
            }
        }
    }))
    .await;
}

/// Both sides add a file after they diverge, and each takes the same node ID. The remote's add
/// is recorded on the file it added, under the node ID the remote latest has it at, and not on
/// the local file that has that node ID in the merge.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_records_the_remote_history_on_its_file() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let base = commit(&repository, &state, Hash::default(), main).await;

        let local = revision_state(&repository, base).await;
        let local_file = add(
            &local,
            repository.clone(),
            ROOT_NODE,
            file("local.txt"),
            "local.txt",
        )
        .await;
        let local_latest = commit(&repository, &local, base, main).await;

        let remote_file = file("remote.txt");
        let remote = revision_state(&repository, base).await;
        let remote_file_in_remote = add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            remote_file,
            "remote.txt",
        )
        .await;
        let remote_latest = commit(&repository, &remote, base, branch_id()).await;
        assert_eq!(remote_file_in_remote, local_file);

        let merged = revision_state(&repository, local_latest).await;
        let remote_file_in_merge = add(
            &merged,
            repository.clone(),
            ROOT_NODE,
            remote_file,
            "remote.txt",
        )
        .await;
        let merged = commit(&repository, &merged, local_latest, branch_id()).await;

        let state =
            weave_as_divergent_merge(&repository, merged, remote_latest, local_latest).await;

        assert_eq!(
            first_parent_history(&repository, &state, remote_file_in_merge).await,
            (remote_latest, remote_file_in_remote)
        );
        assert_ne!(
            first_parent_history(&repository, &state, local_file)
                .await
                .0,
            remote_latest
        );
    }))
    .await;
}

/// A file the local side renamed keeps its node ID and its file ID, so the remote's change to it
/// is recorded on it although no file of the merge is at the path the remote has it at.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_records_the_remote_history_on_a_renamed_file() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        let renamed = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("a.txt"),
            "a.txt",
        )
        .await;
        let base = commit(&repository, &state, Hash::default(), main).await;

        let remote = revision_state(&repository, base).await;
        let changed = Address {
            hash: Hash::from_u64(0x5b),
            context: Context::default(),
        };
        remote
            .node_rewrite(
                &repository,
                renamed,
                &Content {
                    mode: 0o644,
                    size: 11,
                    address: changed,
                },
                Rewrite::Plain,
            )
            .await
            .expect("modifying the file");
        remote
            .node_mark(
                &repository,
                renamed,
                Mark::staged_and_dirty(NodeFlags::StagedModify, NodeFlags::DirtyModify),
            )
            .await
            .expect("staging the modification");
        let remote_latest = commit(&repository, &remote, base, branch_id()).await;

        let local = revision_state(&repository, base).await;
        local
            .node_move_staged(
                repository.clone(),
                renamed,
                ROOT_NODE,
                ("b.txt", lore_storage::hash::hash_string("b.txt")),
                &local.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect("renaming the file");
        let local_latest = commit(&repository, &local, base, main).await;

        let merged = revision_state(&repository, local_latest).await;
        add(
            &merged,
            repository.clone(),
            ROOT_NODE,
            file("merged.txt"),
            "merged.txt",
        )
        .await;
        let merged = commit(&repository, &merged, local_latest, branch_id()).await;

        let state =
            weave_as_divergent_merge(&repository, merged, remote_latest, local_latest).await;

        assert_eq!(
            first_parent_history(&repository, &state, renamed).await,
            (remote_latest, renamed)
        );
    }))
    .await;
}

/// The remote latest numbers a file past every node block the merge holds. The file is found by
/// its path, and no block past the end of the merge is read.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_finds_a_file_numbered_past_the_merge_by_path() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let base = commit(&repository, &state, Hash::default(), main).await;

        let remote = revision_state(&repository, base).await;
        for index in 0..BLOCK_NODE_COUNT {
            let name = format!("remote-{index}.txt");
            add(&remote, repository.clone(), ROOT_NODE, file(&name), &name).await;
        }
        let last_file = file("last.txt");
        let last_in_remote = add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            last_file,
            "last.txt",
        )
        .await;
        let remote_latest = commit(&repository, &remote, base, branch_id()).await;

        let local = revision_state(&repository, base).await;
        add(
            &local,
            repository.clone(),
            ROOT_NODE,
            file("local.txt"),
            "local.txt",
        )
        .await;
        let local_latest = commit(&repository, &local, base, main).await;

        let merged = revision_state(&repository, local_latest).await;
        let last_in_merge = add(
            &merged,
            repository.clone(),
            ROOT_NODE,
            last_file,
            "last.txt",
        )
        .await;
        let merged = commit(&repository, &merged, local_latest, branch_id()).await;

        let state =
            weave_as_divergent_merge(&repository, merged, remote_latest, local_latest).await;
        assert!(NodeBlock::index(last_in_remote) >= state.block_count());

        assert_eq!(
            first_parent_history(&repository, &state, last_in_merge).await,
            (remote_latest, last_in_remote)
        );
    }))
    .await;
}

/// A revision committed on its first parent shares that parent's node IDs, so a directory it
/// renames keeps the history of the change its parent made under it.
#[tokio::test]
async fn weaving_a_revision_on_its_first_parent_records_history_on_a_renamed_directory() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        let renamed = add(&state, repository.clone(), ROOT_NODE, directory("d"), "d").await;
        add(&state, repository.clone(), renamed, file("f.txt"), "f.txt").await;
        let first = commit(&repository, &state, Hash::default(), main).await;

        add(&state, repository.clone(), renamed, file("g.txt"), "g.txt").await;
        let second = commit(&repository, &state, first, main).await;

        state
            .node_move_staged(
                repository.clone(),
                renamed,
                ROOT_NODE,
                ("e", lore_storage::hash::hash_string("e")),
                &state.moves_permit().await.expect("the moves permit"),
                false,
            )
            .await
            .expect("renaming the directory");
        let third = commit(&repository, &state, second, main).await;

        let published = revision_state(&repository, third).await;
        assert_eq!(
            first_parent_history(&repository, &published, renamed).await,
            (second, renamed)
        );
    }))
    .await;
}

/// The remote changes a file in a revision before its latest, and the merge takes the change. The
/// merge's first-parent history of the file names that revision, as the remote latest's does.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_carries_the_remote_history_before_its_latest() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();
        let remote_branch = branch_id();

        let state = State::new();
        let original = file("x.txt");
        let changed_file = add(&state, repository.clone(), ROOT_NODE, original, "x.txt").await;
        let base = commit(&repository, &state, Hash::default(), main).await;
        let changed_address = Address {
            hash: Hash::from_u64(0x5b),
            context: original.address.context,
        };

        let remote = revision_state(&repository, base).await;
        modify(
            &remote,
            &repository,
            changed_file,
            changed_address,
            NodeFlags::StagedModify,
        )
        .await;
        let changed = commit(&repository, &remote, base, remote_branch).await;
        let remote = revision_state(&repository, changed).await;
        add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("y.txt"),
            "y.txt",
        )
        .await;
        let remote_latest = commit(&repository, &remote, changed, remote_branch).await;
        let remote_latest_state = revision_state(&repository, remote_latest).await;
        assert_eq!(
            first_parent_history(&repository, &remote_latest_state, changed_file).await,
            (changed, changed_file)
        );

        let local = revision_state(&repository, base).await;
        add(
            &local,
            repository.clone(),
            ROOT_NODE,
            file("z.txt"),
            "z.txt",
        )
        .await;
        let local_latest = commit(&repository, &local, base, main).await;

        let merged = revision_state(&repository, local_latest).await;
        modify(
            &merged,
            &repository,
            changed_file,
            changed_address,
            NodeFlags::StagedModify | NodeFlags::StagedMerge,
        )
        .await;
        let merged = commit(&repository, &merged, local_latest, branch_id()).await;

        let state =
            weave_as_divergent_merge(&repository, merged, remote_latest, local_latest).await;

        assert_eq!(
            first_parent_history(&repository, &state, changed_file).await,
            (changed, changed_file)
        );
    }))
    .await;
}

/// Each revision committed on its first parent records, for every entry, the revision that last
/// changed it before: a file its last change, a directory the last change below it, and the root
/// nothing. Tree walk attribution reads this record.
#[tokio::test]
async fn weaving_a_revision_on_its_first_parent_records_the_last_change_of_each_entry() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        let dir = add(&state, repository.clone(), ROOT_NODE, directory("a"), "a").await;
        let touched = add(
            &state,
            repository.clone(),
            dir,
            file("touched.bin"),
            "touched.bin",
        )
        .await;
        let untouched = add(
            &state,
            repository.clone(),
            dir,
            file("untouched.bin"),
            "untouched.bin",
        )
        .await;
        let first = commit(&repository, &state, Hash::default(), main).await;

        let change = async |parent: Hash, node_id: NodeID, content: u64| {
            let state = revision_state(&repository, parent).await;
            let address = Address {
                hash: Hash::from_u64(content),
                context: Context::default(),
            };
            modify(
                &state,
                &repository,
                node_id,
                address,
                NodeFlags::StagedModify,
            )
            .await;
            commit(&repository, &state, parent, main).await
        };
        let second = change(first, touched, 0x33).await;
        let third = change(second, touched, 0x44).await;

        let published = revision_state(&repository, third).await;
        let content = published
            .node(repository.clone(), touched)
            .await
            .expect("reading the changed file")
            .address
            .hash;
        assert_eq!(content, Hash::from_u64(0x44));
        let last_change = async |node_id| {
            first_parent_history(&repository, &published, node_id)
                .await
                .0
        };
        assert_eq!(last_change(touched).await, second);
        assert_eq!(last_change(untouched).await, first);
        assert_eq!(last_change(dir).await, second);
        assert!(last_change(ROOT_NODE).await.is_zero());

        let fourth = change(third, untouched, 0x55).await;
        let published = revision_state(&repository, fourth).await;
        assert_eq!(
            first_parent_history(&repository, &published, touched)
                .await
                .0,
            third
        );
    }))
    .await;
}

/// A change of a parent's delta that finds its counterpart at its path alone records nothing on a
/// node an earlier change of the delta found as the same file, and a change that finds its
/// counterpart as the same file always records, over an earlier record by path too.
#[test]
fn a_path_match_never_records_over_a_file_match_in_either_order() {
    use lore_revision::commit::record_once;
    use lore_revision::state::Matched;
    for (first, second, expected) in [
        (Matched::Identity, Matched::Path, [true, false]),
        (Matched::Path, Matched::Identity, [true, true]),
    ] {
        let mut identified = std::collections::HashSet::new();
        assert_eq!(
            [
                record_once(&mut identified, 7, first),
                record_once(&mut identified, 7, second),
            ],
            expected,
            "{first:?} then {second:?}"
        );
    }
}

/// Changes between two trees, built for [`ChangedFiles::of_changes`]: each side of a change holds
/// a file, by its node and a file ID made of one repeated byte, or nothing.
struct FileChanges {
    repository: Arc<RepositoryContext>,
    tree: Arc<State>,
}

impl FileChanges {
    async fn new() -> Self {
        let (immutable, mutable, _) = test_store_create().await.expect("creating the stores");
        Self {
            repository: in_memory::repository(immutable, mutable),
            tree: State::new(),
        }
    }

    /// A change of `action` from `from` to `to`, each the node and the file ID byte of the file
    /// the side holds, or `None` for a side that holds nothing.
    fn change(
        &self,
        action: FileAction,
        from: Option<(NodeID, u8)>,
        to: Option<(NodeID, u8)>,
    ) -> NodeChange {
        NodeChange {
            action,
            flags: lore_revision::change::Flags::None,
            from: self.side(from),
            to: self.side(to),
        }
    }

    /// The side of a change holding the file `file` names, or nothing.
    fn side(&self, file: Option<(NodeID, u8)>) -> NodeChangeState {
        let (node, address, flags) = match file {
            Some((node, file)) => (
                node,
                Address {
                    hash: Hash::default(),
                    context: Context::from([file; 16]),
                },
                NodeFlags::File,
            ),
            None => (INVALID_NODE, Address::default(), NodeFlags::NoFlags),
        };
        NodeChangeState {
            mapping: NodeMapping {
                repository: self.repository.clone(),
                state: self.tree.clone(),
                path: lore_revision::util::path::RelativePath::default(),
                node,
            },
            address,
            observed: None,
            mode: 0,
            flags,
        }
    }
}

/// Files by their IDs, as [`ChangedFiles`] holds them, from pairs of a file ID byte and a node.
fn file_ids(pairs: &[(u8, NodeID)]) -> HashMap<Context, NodeID> {
    pairs
        .iter()
        .map(|&(file, node)| (Context::from([file; 16]), node))
        .collect()
}

/// The files a change between two trees holds at different paths are those it moved and those on
/// either side of a path where it put one file in place of another that the other tree holds at
/// another path, each by its node in both trees. A file it only added, deleted or put in place of
/// another is left out, as neither tree finds it in the other by its file ID.
#[tokio::test]
async fn changed_files_hold_only_the_files_both_trees_hold() {
    let changes = FileChanges::new().await;
    let change = |action, from, to| changes.change(action, from, to);
    let files = ChangedFiles::of_changes(&[
        change(FileAction::Move, Some((1, 11)), Some((2, 11))),
        change(FileAction::Add, None, Some((3, 12))),
        change(FileAction::Delete, Some((4, 13)), None),
        change(FileAction::Keep, Some((5, 14)), Some((5, 15))),
        change(FileAction::Add, None, Some((6, 14))),
        change(FileAction::Delete, Some((7, 15)), None),
        change(FileAction::Keep, Some((8, 16)), Some((8, 17))),
        change(FileAction::Keep, Some((9, 17)), Some((9, 16))),
        change(FileAction::Keep, Some((10, 18)), Some((10, 19))),
    ]);
    assert_eq!(
        files.later,
        file_ids(&[(11, 2), (14, 6), (15, 5), (16, 9), (17, 8)])
    );
    assert_eq!(
        files.earlier,
        file_ids(&[(11, 1), (14, 5), (15, 7), (16, 8), (17, 9)])
    );
}

/// A move whose two sides hold different files, as the diff pairs two paths spelled alike but for
/// case, is the later file put in place of the earlier one, as a kept path whose file changed is:
/// the earlier file is held where the change added it, or put it in place of another file, at
/// another path, and the later file where the change deleted it, or put another file in its place,
/// at another, each by its node in both trees, and neither is held otherwise. A move whose two
/// sides hold one file is held as it is.
#[tokio::test]
async fn changed_files_take_a_move_between_two_files_as_a_replacement() {
    let changes = FileChanges::new().await;
    let change = |action, from, to| changes.change(action, from, to);
    let replacing = || change(FileAction::Move, Some((1, 11)), Some((2, 12)));
    for (case, list, later, earlier) in [
        (
            "a file moved away",
            vec![replacing(), change(FileAction::Add, None, Some((3, 11)))],
            file_ids(&[(11, 3)]),
            file_ids(&[(11, 1)]),
        ),
        (
            "a file moved in",
            vec![replacing(), change(FileAction::Delete, Some((4, 12)), None)],
            file_ids(&[(12, 2)]),
            file_ids(&[(12, 4)]),
        ),
        (
            "two files swapped",
            vec![
                replacing(),
                change(FileAction::Move, Some((5, 12)), Some((6, 11))),
            ],
            file_ids(&[(11, 6), (12, 2)]),
            file_ids(&[(11, 1), (12, 5)]),
        ),
        (
            "a file replaced alone",
            vec![
                replacing(),
                change(FileAction::Move, Some((7, 13)), Some((8, 13))),
            ],
            file_ids(&[(13, 8)]),
            file_ids(&[(13, 7)]),
        ),
    ] {
        let files = ChangedFiles::of_changes(&list);
        assert_eq!(files.later, later, "{case}");
        assert_eq!(files.earlier, earlier, "{case}");
    }
}

/// A merge of a branch that edited `Dir/a.txt` into one that edited `Dir/b.txt`, committed in
/// memory: the repository, the merge's revision, its first and second parents, and the node of
/// `Dir/a.txt`, which the merge changed. Each file holds one node ID in every revision.
async fn a_merge_of_two_edits() -> (Arc<RepositoryContext>, Hash, (Hash, Hash), NodeID) {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();
        let state = State::new();
        let directory_node = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("Dir"),
            "Dir",
        )
        .await;
        let mut files = Vec::new();
        for name in ["a.txt", "b.txt"] {
            let file = file(name);
            let node = add(&state, repository.clone(), directory_node, file, name).await;
            files.push((node, file.address.context));
        }
        let base = commit(&repository, &state, Hash::default(), main).await;
        let first = edit(&repository, base, &[files[1]], 0x51).await;
        let second = edit(&repository, base, &[files[0]], 0x52).await;
        let merged = edit(&repository, first, &[files[0]], 0x52).await;
        (repository, merged, (first, second), files[0].0)
    }))
    .await
}

/// A revision on `revision`, on a branch of its own, that gives each of `files`, a node and the file
/// ID of the file it holds, the content `content`.
async fn edit(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    files: &[(NodeID, Context)],
    content: u64,
) -> Hash {
    let state = revision_state(repository, revision).await;
    for &(node, context) in files {
        modify(
            &state,
            repository,
            node,
            Address {
                hash: Hash::from_u64(content),
                context,
            },
            NodeFlags::StagedModify,
        )
        .await;
    }
    commit(repository, &state, revision, branch_id()).await
}

/// The weave of a merge whose parents changed files that hold one node ID on every side, so that it
/// runs no diff, checks for a cancel before each change of the first parent's own delta, before it
/// reads the second parent, and in each of its loops over the second parent's side that this
/// merge reaches: the nodes the merge changed, the second parent's delta and the deferred changes
/// of that delta. A cancel at each of those checks fails it with `Cancelled`.
#[tokio::test]
async fn weaving_a_merge_that_runs_no_diff_stops_at_a_cancel_before_each_change() {
    use lore_revision::commit::test_util::count_second_parent_diffs_in;
    use lore_revision::commit::test_util::second_parent_diffs;

    let (repository, merged, parents, edited) = a_merge_of_two_edits().await;
    count_second_parent_diffs_in(repository.id);
    assert_weave_stops_at_each_check(
        || {
            let repository = repository.clone();
            async move {
                in_memory::try_weave_as_merge(&repository, merged, parents, &[edited])
                    .await
                    .map(drop)
            }
        },
        5,
        7,
    )
    .await;
    assert_eq!(
        second_parent_diffs(repository.id),
        0,
        "the weave runs no diff"
    );
}

/// The weave of a revision with one parent checks for a cancel before each change of the parent's
/// own delta it records, and a cancel there fails it with `Cancelled`.
#[tokio::test]
async fn weaving_a_revision_with_one_parent_stops_at_a_cancel_before_each_change() {
    let (repository, merged, (first, _), _) = a_merge_of_two_edits().await;
    assert_weave_stops_at_each_check(
        || {
            let repository = repository.clone();
            async move {
                in_memory::try_weave_as_merge(&repository, merged, (first, Hash::default()), &[])
                    .await
                    .map(drop)
            }
        },
        1,
        2,
    )
    .await;
}

/// The weave of a merge's second parent, whose latest revision edited a file in a directory where
/// the merge holds a link, looks for the file at its path in the merge without reading the linked
/// revision, and succeeds where the store lacks that revision.
#[tokio::test]
async fn weaving_a_merge_reads_no_linked_revision_for_a_path_below_a_link() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let main = branch_id();

        let state = State::new();
        let directory_node = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("Lib"),
            "Lib",
        )
        .await;
        let original = file("a.txt");
        let edited = add(
            &state,
            repository.clone(),
            directory_node,
            original,
            "a.txt",
        )
        .await;
        let base = commit(&repository, &state, Hash::default(), main).await;

        let feature = edit(
            &repository,
            base,
            &[(edited, original.address.context)],
            0x5b,
        )
        .await;

        let linked = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let missing = Hash::from_u64(0x77);
        let merged = State::new();
        let mount = add(
            &merged,
            repository.clone(),
            ROOT_NODE,
            in_memory::link_node("Lib", linked, missing),
            "Lib",
        )
        .await;
        merged
            .link_add(
                repository.clone(),
                linked,
                lore_base::types::BranchId::default(),
                missing,
                mount,
                lore_revision::link::LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
        let merged = commit(&repository, &merged, Hash::default(), branch_id()).await;
        let link_repository = repository.to_link_context(linked).await;
        assert!(
            State::deserialize(link_repository, missing).await.is_err(),
            "the store lacks the linked revision"
        );

        in_memory::weave_as_merge(&repository, merged, (Hash::default(), feature), &[]).await;
    }))
    .await;
}

/// The weave of a merge's second parent gives a link the merge changed the history the second
/// parent holds for the link at its path, where the link has another node ID in the merge: a link
/// has no file ID, and the walk of the path ends at the link. The second parent's latest revision
/// adds a file after the link, so that its own delta doesn't name the link, and only the copy of
/// the second parent's history at the link's path gives the link that history.
#[tokio::test]
async fn weaving_a_merge_gives_a_merged_link_the_second_parents_history_at_its_path() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("a.txt"),
            "a.txt",
        )
        .await;
        let base = commit(&repository, &state, Hash::default(), branch_id()).await;

        let linked = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let feature_branch = branch_id();
        let (feature, link_in_feature) = adding_a_link(&repository, base, linked, None).await;
        let link_added = commit(&repository, &feature, base, feature_branch).await;
        let feature = revision_state(&repository, link_added).await;
        add(
            &feature,
            repository.clone(),
            ROOT_NODE,
            file("b.txt"),
            "b.txt",
        )
        .await;
        let feature = commit(&repository, &feature, link_added, feature_branch).await;
        let (merged, link_in_merge) = adding_a_link(&repository, base, linked, Some("c.txt")).await;
        let merged = commit(&repository, &merged, base, branch_id()).await;
        assert_ne!(
            link_in_merge, link_in_feature,
            "the link has another node ID in the merge"
        );

        let state =
            in_memory::weave_as_merge(&repository, merged, (base, feature), &[link_in_merge]).await;
        assert_eq!(
            node_history(&repository, &state, link_in_merge, 1).await,
            (link_added, link_in_feature)
        );
    }))
    .await;
}

/// The tree of `parent` with a link to `linked` added at `Lib`, after a file named `before` where
/// one is given, and the node of the link.
async fn adding_a_link(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    linked: lore_revision::lore::RepositoryId,
    before: Option<&'static str>,
) -> (Arc<State>, NodeID) {
    let pin = Hash::from_u64(0x77);
    let state = revision_state(repository, parent).await;
    if let Some(name) = before {
        add(&state, repository.clone(), ROOT_NODE, file(name), name).await;
    }
    let link = in_memory::link_node("Lib", linked, pin);
    let mount = add(&state, repository.clone(), ROOT_NODE, link, "Lib").await;
    state
        .link_add(
            repository.clone(),
            linked,
            lore_base::types::BranchId::default(),
            pin,
            mount,
            lore_revision::link::LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
    (state, mount)
}

/// The weave of a merge of divergent history gives a link both lines added, which the merge leaves
/// as the remote holds it, the history the remote latest holds for it, whether the link has one
/// node ID in both trees or two.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_gives_a_link_both_lines_hold_the_remote_history() {
    in_memory::run(|repository| async move {
        let linked = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let with_file = async |state: Arc<State>, name: &'static str, parent: Hash| {
            add(&state, repository.clone(), ROOT_NODE, file(name), name).await;
            commit(&repository, &state, parent, branch_id()).await
        };
        let base = with_file(State::new(), "a.txt", Hash::default()).await;
        let (remote, link_in_remote) = adding_a_link(&repository, base, linked, None).await;
        let link_added = commit(&repository, &remote, base, branch_id()).await;
        let remote = revision_state(&repository, link_added).await;
        let remote_latest = with_file(remote, "b.txt", link_added).await;

        for (before, shares_node_id) in [(None, true), (Some("c.txt"), false)] {
            let (local, link) = adding_a_link(&repository, base, linked, before).await;
            assert_eq!(link == link_in_remote, shares_node_id);
            let local_latest = commit(&repository, &local, base, branch_id()).await;
            let merged = revision_state(&repository, local_latest).await;
            let merged = with_file(merged, "b.txt", local_latest).await;

            let state =
                weave_as_divergent_merge(&repository, merged, remote_latest, local_latest).await;
            assert_eq!(
                first_parent_history(&repository, &state, link).await,
                (link_added, link_in_remote),
                "sharing the node ID: {shares_node_id}"
            );
        }
    })
    .await;
}

/// The weave of a merge of divergent history gives a file with a zero file ID, which its path alone
/// finds in the remote latest, the history the remote latest holds for it, where merging changed the
/// file and where both lines changed it alike.
#[tokio::test]
async fn weaving_a_merge_of_divergent_history_gives_a_file_with_no_file_id_the_remote_history() {
    in_memory::run(|repository| async move {
        const NAMES: [&str; 3] = ["unnamed.txt", "remote.txt", "local.txt"];
        let state = State::new();
        let mut files = Vec::new();
        for name in NAMES {
            let mut node = file(name);
            if name == NAMES[0] {
                node.address.context = Context::default();
            }
            let node_id = add(&state, repository.clone(), ROOT_NODE, node, name).await;
            files.push((node_id, node.address.context));
        }
        let base = commit(&repository, &state, Hash::default(), branch_id()).await;
        let edited = edit(&repository, base, &files[..1], 1).await;
        let remote_latest = edit(&repository, edited, &files[1..2], 2).await;
        let (unnamed, context) = files[0];

        for by_merging in [true, false] {
            let mut local_latest = edit(&repository, base, &files[2..], 3).await;
            if !by_merging {
                local_latest = edit(&repository, local_latest, &files[..1], 1).await;
            }
            let merged = revision_state(&repository, local_latest).await;
            let content = Address {
                hash: Hash::from_u64(1),
                context,
            };
            if by_merging {
                modify(
                    &merged,
                    &repository,
                    unnamed,
                    content,
                    NodeFlags::StagedModify,
                )
                .await;
            }
            let merged = commit(&repository, &merged, local_latest, branch_id()).await;
            let merging: &[NodeID] = if by_merging { &[unnamed] } else { &[] };
            let parents = (remote_latest, local_latest);
            let state =
                weave_as_divergent_merge_changing(&repository, merged, parents, merging).await;
            assert_eq!(
                first_parent_history(&repository, &state, unnamed).await,
                (edited, unnamed),
                "changed by merging {by_merging}"
            );
        }
    })
    .await;
}

/// A read that fails in the weave of a merge's second parent fails the weave rather than leaving a
/// node without the second parent's history, with `AddressNotFound`, as the store has no remote to
/// read the block from instead. In the loop over the nodes the merge changed: the second parent's
/// node block that holds the merged file, read for the node with the file's node ID, or the merged
/// directory, read on the walk of its path, and its file metadata block that holds the merged
/// file's history. In the loop over the second parent's own delta: its node block that holds a
/// change of that delta, and the merge's file metadata block that holds a node a change records on,
/// found as the same file or, for a directory, at its path alone, and the merge's file metadata
/// block that holds the merged file, read for the copy of the second parent's history. Where the
/// merge, a tree built anew, holds the merged file at another node and path: the second parent's
/// file metadata block that holds the history of the node the diff of the merge against the second
/// parent finds, and a node block of the second parent that only that diff reads, which runs to its
/// end as the merge lacks the file the second parent's latest revision edits. The parents hold the
/// merged file and a directory in their second node block, and a file of that directory in their
/// third, and neither parent's delta names a node of the second block unless the case says so, so a
/// read of that block fails nothing where the merge changed nothing. The merge on the first parent
/// edits the merged file and the directory's file, so that it changes the directory too.
#[tokio::test]
async fn weaving_a_merge_fails_where_a_read_of_the_second_parents_half_fails() {
    use lore_base::types::TypedBytes as _;
    use lore_revision::commit::CommitError;
    use lore_storage::StoreError;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;

    /// The block a case refuses to read, by its index in its revision's lists.
    #[derive(Clone, Copy, Debug)]
    enum Refused {
        SecondParentNodes(usize),
        SecondParentMetadata(usize),
        MergeMetadata(usize),
    }
    /// What the merge changed, marked as merged: in the merge on the first parent, the merged file
    /// or the directory; or, in a merge built anew, the merged file at another node and path.
    #[derive(Clone, Copy, Debug)]
    enum Merging {
        File,
        Directory,
        MovedFile,
        Nothing,
    }
    /// The file the second parent's latest revision edits: one of the first node block, the
    /// merged file, in the second block, or the directory's file, in the third.
    #[derive(Clone, Copy, Debug)]
    enum LatestEditsFile {
        InFirstBlock,
        Merged,
        InDirectory,
    }

    for (refused, merging, latest_edit, fails) in [
        (
            Refused::SecondParentNodes(1),
            Merging::File,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentNodes(1),
            Merging::Directory,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentMetadata(1),
            Merging::File,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentNodes(0),
            Merging::Nothing,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::MergeMetadata(1),
            Merging::Nothing,
            LatestEditsFile::Merged,
            true,
        ),
        (
            Refused::MergeMetadata(1),
            Merging::Nothing,
            LatestEditsFile::InDirectory,
            true,
        ),
        (
            Refused::MergeMetadata(1),
            Merging::File,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentMetadata(1),
            Merging::MovedFile,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentNodes(2),
            Merging::MovedFile,
            LatestEditsFile::InFirstBlock,
            true,
        ),
        (
            Refused::SecondParentNodes(1),
            Merging::Nothing,
            LatestEditsFile::InFirstBlock,
            false,
        ),
    ] {
        let case = format!(
            "{refused:?}, merging {merging:?}, the second parent's latest edits {latest_edit:?}"
        );
        let (immutable, mutable, execution) =
            test_store_create().await.expect("creating the stores");
        let failing = Arc::new(parking_lot::Mutex::new(None::<Hash>));
        let refusing = failing.clone();
        let immutable = HookedImmutableStore::wrap(immutable, move |call, _, address| {
            if matches!(call, ImmutableCall::Get | ImmutableCall::GetMetadata)
                && *refusing.lock() == Some(address.hash)
            {
                Err(StoreError::internal("the test fails this read"))
            } else {
                Ok(())
            }
        });
        let woven = in_place(LORE_CONTEXT.scope(execution, async {
            let repository = in_memory::repository(immutable, mutable);
            let state = State::new();
            let adding = async |state: &State, parent: NodeID, file: Node, name: &str| {
                let node = add(state, repository.clone(), parent, file, name).await;
                (node, file.address.context)
            };
            let mut files = Vec::new();
            for index in 1..BLOCK_NODE_COUNT {
                let name = format!("f-{index}.txt");
                files.push(adding(&state, ROOT_NODE, file(&name), &name).await);
            }
            let merged_file_node = file("x.txt");
            let merged_file = adding(&state, ROOT_NODE, merged_file_node, "x.txt").await;
            let sub = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                directory("Sub"),
                "Sub",
            )
            .await;
            for index in 2..BLOCK_NODE_COUNT {
                let name = format!("g-{index}.txt");
                adding(&state, ROOT_NODE, file(&name), &name).await;
            }
            let directorys_file = adding(&state, sub, file("y.txt"), "y.txt").await;
            assert_eq!(
                [merged_file.0, sub, directorys_file.0].map(NodeBlock::index),
                [1, 1, 2],
                "the nodes' blocks"
            );
            let base = commit(&repository, &state, Hash::default(), branch_id()).await;
            let first = edit(&repository, base, &[files[1]], 0x51).await;
            let second_edit = edit(&repository, base, &[merged_file], 0x52).await;
            let latest_edited = match latest_edit {
                LatestEditsFile::InFirstBlock => files[2],
                LatestEditsFile::Merged => merged_file,
                LatestEditsFile::InDirectory => directorys_file,
            };
            let second = edit(&repository, second_edit, &[latest_edited], 0x53).await;
            let (merged, changed) = match merging {
                Merging::MovedFile => {
                    let rebuilt = State::new();
                    let rebuilt_directory = add(
                        &rebuilt,
                        repository.clone(),
                        ROOT_NODE,
                        directory("Sub"),
                        "Sub",
                    )
                    .await;
                    adding(&rebuilt, rebuilt_directory, file("y.txt"), "y.txt").await;
                    let moved = Node {
                        name_hash: lore_storage::hash::hash_string("z.txt"),
                        ..merged_file_node
                    };
                    let (moved, _) = adding(&rebuilt, ROOT_NODE, moved, "z.txt").await;
                    (
                        commit(&repository, &rebuilt, Hash::default(), branch_id()).await,
                        vec![moved],
                    )
                }
                Merging::File | Merging::Directory | Merging::Nothing => {
                    let merged =
                        edit(&repository, first, &[merged_file, directorys_file], 0x54).await;
                    let changed = match merging {
                        Merging::File => vec![merged_file.0],
                        Merging::Directory => vec![sub],
                        Merging::MovedFile | Merging::Nothing => Vec::new(),
                    };
                    (merged, changed)
                }
            };

            let blocks = async |revision: Hash| -> (Vec<Hash>, Vec<Hash>) {
                let (nodes, metadata) = revision_state(&repository, revision)
                    .await
                    .block_address_lists(repository.clone())
                    .await
                    .expect("the block addresses");
                (
                    nodes.as_type_slice::<Hash>().to_vec(),
                    metadata.as_type_slice::<Hash>().to_vec(),
                )
            };
            let (second_nodes, second_metadata) = blocks(second).await;
            let (merge_nodes, merge_metadata) = blocks(merged).await;
            let refused_block = match refused {
                Refused::SecondParentNodes(index) => second_nodes[index],
                Refused::SecondParentMetadata(index) => second_metadata[index],
                Refused::MergeMetadata(index) => merge_metadata[index],
            };
            assert_eq!(
                [
                    &second_nodes,
                    &second_metadata,
                    &merge_nodes,
                    &merge_metadata
                ]
                .iter()
                .flat_map(|list| list.iter())
                .filter(|&&block| block == refused_block)
                .count(),
                1,
                "{case}: no other block of the trees the weave reads is the one refused"
            );
            *failing.lock() = Some(refused_block);
            in_memory::try_weave_as_merge(&repository, merged, (first, second), &changed)
                .await
                .map(drop)
        }))
        .await;
        if fails {
            assert!(
                matches!(woven, Err(CommitError::AddressNotFound(_))),
                "{case}: {:?}",
                woven.err()
            );
        } else {
            assert!(woven.is_ok(), "{case}: {:?}", woven.err());
        }
    }
}
