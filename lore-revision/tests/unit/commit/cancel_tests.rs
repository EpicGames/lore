// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A commit stopped at each place it takes a cancel.
//!
//! Each sweep counts the checks and waits of a commit run to its end, then makes the same commit on
//! a fresh instance once for each of them, cancelled there. A commit stopped before the record that
//! publishes its revision fails with `Cancelled` and leaves the current anchor, the staged anchor,
//! the instance's branch latest, the commit intent and the latest of each linked branch as they
//! were, and the same commit made again with no cancel commits what was staged. A commit cancelled
//! once it has published its revision runs to its end. Every stop that fails comes before every
//! stop that commits.

#![allow(clippy::disallowed_methods)] // Test fixtures edit the working tree directly.

use std::collections::BTreeSet;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommitOptions;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkFlags;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_storage::ImmutableStore;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;

use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::linked_node;
use crate::dirty_move_fixture::removed;
use crate::dirty_move_fixture::written;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::TestRepository;
use crate::helper::cancellable_test_execution;
use crate::helper::in_memory;
use crate::helper::linked_tree;
use crate::helper::mount_at;
use crate::helper::mount_intermediate_at;
use crate::helper::test_commit;
use crate::helper::test_file_write;
use crate::helper::test_repository_create;

/// What one commit of a sweep came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Run to its end with no stop, after this many checks and waits.
    Counted(usize),
    /// Stopped before it published its revision.
    Cancelled,
    /// Cancelled once it had published its revision, and run to its end.
    Committed,
}

/// Runs `work` as a call whose sweep cancels it at its `stop`th check or wait, counted from one,
/// or only counts them where `stop` is zero. Answers what `work` answered, where the sweep cancelled
/// it, and how many checks and waits it counted.
pub(crate) async fn swept<T>(
    stop: usize,
    work: impl Future<Output = T>,
) -> (T, Option<&'static Location<'static>>, usize) {
    let call = Cancellation::new();
    let sweep = test_util::start_sweep(&call, stop);
    let output = LORE_CONTEXT
        .scope(cancellable_test_execution(call), work)
        .await;
    test_util::end_sweep(&sweep);
    (output, sweep.stopped_at(), sweep.sites().len())
}

/// The files the sweeps of a test stopped a call in, by their paths with `/` between their parts.
pub(crate) type StoppedIn = Arc<parking_lot::Mutex<BTreeSet<String>>>;

/// Notes in `stopped_in` the file of `stopped_at`, where the sweep stopped a call.
pub(crate) fn note_stop(stopped_in: &StoppedIn, stopped_at: Option<&Location<'_>>) {
    if let Some(at) = stopped_at {
        stopped_in.lock().insert(at.file().replace('\\', "/"));
    }
}

/// The outcome of a commit `swept` answered for `stop`: counted where `stop` is zero, cancelled
/// where it failed with `Cancelled` at the check the sweep stopped it at, and committed where it
/// succeeded although stopped. Any other failure fails the test.
pub(crate) fn outcome<T>(
    stop: usize,
    swept: (Result<T, CommitError>, Option<&Location<'_>>, usize),
) -> Outcome {
    outcome_of(stop, swept, CommitError::is_cancelled)
}

/// [`outcome`] for a call whose error `cancelled` tells as a cancel.
pub(crate) fn outcome_of<T, E: std::fmt::Display>(
    stop: usize,
    (result, stopped_at, counted): (Result<T, E>, Option<&Location<'_>>, usize),
    cancelled: fn(&E) -> bool,
) -> Outcome {
    if stop == 0 {
        if let Err(error) = result {
            panic!("the call run to its end failed: {error}");
        }
        return Outcome::Counted(counted);
    }
    let at = stopped_at.expect("the sweep reaches the check");
    match result {
        Ok(_) => Outcome::Committed,
        Err(error) if cancelled(&error) => Outcome::Cancelled,
        Err(error) => panic!("stopped at {at}: {error}"),
    }
}

/// Counts the checks and waits of `scenario` run to its end, then runs it once stopped at each, and
/// answers the outcome of each stop in order, asserting that every stop that fails comes before
/// every stop that commits. `scenario` builds its own instance for each run.
pub(crate) async fn sweep<F, Fut>(scenario: F) -> Vec<Outcome>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let Outcome::Counted(counted) = scenario(0).await else {
        panic!("the commit run to its end is counted");
    };
    assert!(counted > 0, "the commit takes a cancel somewhere");
    let mut outcomes = Vec::with_capacity(counted);
    for stop in 1..=counted {
        outcomes.push(scenario(stop).await);
    }
    let first_committed = outcomes
        .iter()
        .position(|outcome| *outcome == Outcome::Committed)
        .unwrap_or(outcomes.len());
    assert!(
        outcomes[first_committed..]
            .iter()
            .all(|outcome| *outcome == Outcome::Committed),
        "every stop that fails comes before every stop that commits: {outcomes:?}"
    );
    outcomes
}

/// The records a cancelled commit leaves as they were.
#[derive(Debug, PartialEq)]
pub(crate) struct Records {
    current: (Hash, BranchId),
    staged: Option<Hash>,
    latest: Option<Hash>,
    intent: Hash,
    /// The latest of the instance's branch in each linked repository the test names.
    linked: Vec<Option<Hash>>,
}

impl Records {
    /// The records of the instance `repository` opens, with the latest of its branch in each of
    /// `linked`.
    pub(crate) async fn of(repository: &Arc<RepositoryContext>, linked: &[RepositoryId]) -> Self {
        let current = lore_revision::instance::load_current_anchor_boxed(repository)
            .await
            .expect("the current anchor");
        let mut linked_latest = Vec::with_capacity(linked.len());
        for id in linked {
            let context = repository.to_link_context(*id).await;
            linked_latest.push(branch::load_latest_local(context, current.1).await.ok());
        }
        Self {
            current,
            staged: lore_revision::instance::load_staged_revision(repository)
                .await
                .expect("the staged anchor"),
            latest: branch::load_latest_local(repository.clone(), current.1)
                .await
                .ok(),
            intent: lore_revision::instance::load_commit_intent(repository)
                .await
                .expect("the commit intent"),
            linked: linked_latest,
        }
    }

    /// The current revision.
    pub(crate) fn current(&self) -> Hash {
        self.current.0
    }

    /// The commit intent.
    pub(crate) fn intent(&self) -> Hash {
        self.intent
    }

    /// The latest of the instance's branch in each linked repository the test names.
    pub(crate) fn linked(&self) -> &[Option<Hash>] {
        &self.linked
    }
}

/// Runs `test` on an instance of its own, on in-memory stores, answering what it answers.
pub(crate) async fn on_instance<T, Fut>(test: impl FnOnce(TestRepository) -> Fut) -> T
where
    Fut: Future<Output = T>,
{
    on_instance_over(|store| store, test).await
}

/// [`on_instance`], with the immutable store `over` makes of the in-memory one.
async fn on_instance_over<T, Fut>(
    over: impl FnOnce(Arc<dyn ImmutableStore>) -> Arc<dyn ImmutableStore>,
    test: impl FnOnce(TestRepository) -> Fut,
) -> T
where
    Fut: Future<Output = T>,
{
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let instance = test_repository_create(
                over(immutable_store),
                mutable_store,
                RepositoryId::from(uuid::Uuid::now_v7()),
            )
            .await;
            test(instance).await
        })
        .await
}

/// Stages every change of `instance`'s working tree, as a scan finds it.
async fn stage_all(instance: &TestRepository) {
    lore_revision::file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
        StageOptions {
            scan: true,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to stage the working tree");
}

/// Commits what `instance` holds staged with `options`, as the sweep's call.
async fn commit_with(
    instance: &TestRepository,
    options: CommitOptions,
) -> Result<Hash, CommitError> {
    lore_revision::commit::commit_boxed(instance.repository.clone(), &instance.write_token, options)
        .await
}

/// Asserts what a commit stopped with `outcome` left, against `before`, the records before it:
/// cancelled, the records as they were; committed, the revision current, the branch's latest, no
/// intent left and each linked latest moved.
async fn assert_left(
    instance: &TestRepository,
    linked: &[RepositoryId],
    before: &Records,
    outcome: Outcome,
) {
    let after = Records::of(&instance.repository, linked).await;
    match outcome {
        Outcome::Cancelled => assert_eq!(&after, before, "a cancelled commit changes no record"),
        Outcome::Committed => {
            assert_ne!(after.current(), before.current(), "the revision is current");
            assert_eq!(after.latest, Some(after.current()));
            assert_eq!(after.intent, Hash::default());
            for (moved, was) in after.linked.iter().zip(&before.linked) {
                assert_ne!(moved, was, "the linked branch moved");
            }
        }
        Outcome::Counted(_) => {}
    }
}

const TREE: [&str; 4] = ["a/one.txt", "a/b/two.txt", "c/three.txt", "four.txt"];

/// The content of a file stored as several fragments: a megabyte no two runs of which repeat.
fn several_fragments() -> Vec<u8> {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    (0..1 << 20)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 56) as u8
        })
        .collect()
}

/// A commit of edits, adds, one of a file of several fragments, and a delete in several
/// directories, stopped at `stop`. A cancelled commit leaves the records as they were, and the
/// commit made again commits the edits.
async fn commit_of_edits_stopped_at(stop: usize, stopped_in: StoppedIn) -> Outcome {
    on_instance(|instance| async move {
        committed(&instance, &TREE).await;
        test_file_write(&instance.path.join("a/one.txt"), b"edited one");
        test_file_write(&instance.path.join("a/b/two.txt"), b"edited two");
        written(&instance, &["d/five.txt"]);
        test_file_write(&instance.path.join("d/large.bin"), &several_fragments());
        removed(&instance, "four.txt");
        stage_all(&instance).await;
        let before = Records::of(&instance.repository, &[]).await;

        let swept = swept(
            stop,
            commit_with(&instance, CommitOptions::new("Edits".into())),
        )
        .await;
        note_stop(&stopped_in, swept.1);
        let outcome = outcome(stop, swept);
        assert_left(&instance, &[], &before, outcome).await;
        if outcome == Outcome::Cancelled {
            let state = test_commit(&instance, "Edits").await;
            assert_eq!(state.parent_self(), before.current());
        }
        outcome
    })
    .await
}

/// A commit of a working tree stops at each check before it publishes its revision, its own walk,
/// fragmenting, rehash and save among them as well as the stores' checks between fragments, leaving
/// the records as they were, and the commit made again succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_stopped_before_it_publishes_leaves_the_records_as_they_were() {
    let stopped_in = StoppedIn::default();
    let outcomes = sweep(|stop| commit_of_edits_stopped_at(stop, stopped_in.clone())).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
    let stopped_in = stopped_in.lock();
    for file in [
        "lore-revision/src/commit.rs",
        "lore-storage/src/fragment_engine.rs",
    ] {
        assert!(
            stopped_in.contains(file),
            "stopped in {file}: {stopped_in:?}"
        );
    }
}

/// A commit stopped at its first check has read no revision's state from the store: it stops at its
/// start, before it loads the staged and current states to check the staged links, and leaves the
/// records as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_stopped_at_its_first_check_has_read_no_state() {
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let counting = move |store| -> Arc<dyn ImmutableStore> {
        HookedImmutableStore::wrap(store, move |call, _, _| {
            if call == ImmutableCall::Get {
                counted.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })
    };
    on_instance_over(counting, |instance| async move {
        committed(&instance, &TREE).await;
        test_file_write(&instance.path.join("a/one.txt"), b"edited one");
        stage_all(&instance).await;
        let before = Records::of(&instance.repository, &[]).await;
        reads.store(0, Ordering::Relaxed);

        let swept = swept(1, commit_with(&instance, CommitOptions::new("Edit".into()))).await;
        let read = reads.load(Ordering::Relaxed);

        assert_eq!(outcome(1, swept), Outcome::Cancelled);
        assert_eq!(read, 0, "the commit read no state before its first check");
        assert_left(&instance, &[], &before, Outcome::Cancelled).await;
    })
    .await;
}

/// The linked repository [`commit_through_a_link_stopped_at`] mounts at `vendor`.
fn vendor() -> RepositoryId {
    RepositoryId::from([0x5c; 16])
}

/// Commits `other.txt`, then a link mounted at `vendor` whose tree holds the file
/// `src/Intermediate`, and edits that file and `other.txt`, staged.
async fn linked_and_edited(instance: &TestRepository, linked: RepositoryId) {
    committed(instance, &["other.txt"]).await;
    mount_intermediate_at(&instance.repository, "vendor", linked, true).await;
    written(instance, &["vendor/src/Intermediate"]);
    test_commit(instance, "Linked").await;
    test_file_write(&instance.path.join("vendor/src/Intermediate"), b"edited");
    test_file_write(&instance.path.join("other.txt"), b"edited");
    stage_all(instance).await;
}

/// A commit of edits inside a link and beside it, or of the link alone where `alone`, stopped at
/// `stop`. The link's revision is stored and its branch moved in the walk, before the instance's
/// revision exists, so a cancelled commit moves the link's branch back to the latest it replaced.
async fn commit_through_a_link_stopped_at(stop: usize, alone: bool) -> Outcome {
    on_instance(|instance| async move {
        let linked = vendor();
        linked_and_edited(&instance, linked).await;
        let before = Records::of(&instance.repository, &[linked]).await;
        let options = CommitOptions {
            link: alone.then(|| "vendor".to_string()),
            ..CommitOptions::new("Through the link".into())
        };

        let outcome = outcome(
            stop,
            swept(stop, commit_with(&instance, options.clone())).await,
        );
        match outcome {
            Outcome::Cancelled => {
                assert_left(&instance, &[linked], &before, outcome).await;
                commit_with(&instance, options)
                    .await
                    .expect("the commit made again");
                let after = Records::of(&instance.repository, &[linked]).await;
                assert_ne!(after.linked, before.linked, "the link's branch moved");
            }
            Outcome::Committed if alone => {
                let after = Records::of(&instance.repository, &[linked]).await;
                assert_ne!(after.linked, before.linked, "the link's branch moved");
                assert_ne!(
                    after.staged, before.staged,
                    "the parent stages the link's pin"
                );
            }
            Outcome::Committed => assert_left(&instance, &[linked], &before, outcome).await,
            Outcome::Counted(_) => {}
        }
        if !alone {
            let (current, _) =
                lore_revision::instance::load_current_anchor_boxed(&instance.repository)
                    .await
                    .expect("the current anchor");
            let state =
                lore_revision::state::State::deserialize(instance.repository.clone(), current)
                    .await
                    .expect("the committed state");
            let file = linked_node(&instance, &state, "vendor/src/Intermediate").await;
            assert!(
                file.is_some_and(|node| node.size == 6),
                "the link's edit is committed"
            );
        }
        outcome
    })
    .await
}

/// A commit through a link stops at each check before it publishes the instance's revision, with
/// the link's branch back at the latest it replaced, and the commit made again moves it.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_through_a_link_stopped_before_it_publishes_moves_the_links_branch_back() {
    let outcomes = sweep(|stop| commit_through_a_link_stopped_at(stop, false)).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
}

/// A commit of a link alone stops at each check before the link's branch latest, leaving every
/// record as it was, and once it has stored that latest runs to the parent's staged anchor.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_of_a_link_alone_stops_only_before_the_links_branch_latest() {
    let outcomes = sweep(|stop| commit_through_a_link_stopped_at(stop, true)).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
}

/// A revision of the repository `outer` holding the link `sub/inner` to `pin` of `inner`,
/// registered as the links of a committed revision are.
async fn outer_tree_linking(
    instance: &TestRepository,
    outer: RepositoryId,
    (inner, pin): (RepositoryId, Hash),
) -> Hash {
    let linked = instance.repository.to_link_context(outer).await;
    let tree = State::new();
    let sub = tree
        .node_add(
            linked.clone(),
            ROOT_NODE,
            Node {
                name_hash: lore_storage::hash::hash_string("sub"),
                ..Default::default()
            },
            "sub",
        )
        .await
        .expect("Adding the link's directory failed");
    let link = tree
        .node_add(
            linked.clone(),
            sub,
            in_memory::link_node("inner", inner, pin),
            "inner",
        )
        .await
        .expect("Adding the link failed");
    tree.link_add(
        linked.clone(),
        inner,
        BranchId::default(),
        pin,
        link,
        LinkFlags::NoFlags,
    )
    .await
    .expect("Registering the link failed");
    tree.set_revision_number(1);
    tree.serialize(
        linked,
        instance
            .repository
            .try_write_token()
            .expect("The repository was opened for writing"),
    )
    .await
    .expect("Serializing the linked tree failed")
}

/// A commit of an edit inside a link nested in the link mounted at `vendor`, or of that nested link
/// alone where `alone`, stopped at `stop`. The walk commits the inner linked repository inside the
/// outer one's commit, so a cancelled commit moves both branches back to the latest each replaced.
/// A commit of the nested link alone takes no cancel from the inner one's branch latest on, the
/// commit of the outer repository included, so a stop there commits both.
async fn commit_through_nested_links_stopped_at(stop: usize, alone: bool) -> Outcome {
    on_instance(|instance| async move {
        let (inner, outer) = (
            RepositoryId::from([0x6d; 16]),
            RepositoryId::from([0x6e; 16]),
        );
        committed(&instance, &["other.txt"]).await;
        let file = Node {
            flags: NodeFlags::File.bits(),
            ..Default::default()
        };
        let (inner_pin, _) = linked_tree(&instance.repository, inner, &[("c.txt", file)]).await;
        let outer_pin = outer_tree_linking(&instance, outer, (inner, inner_pin)).await;
        mount_at(
            &instance.repository,
            "vendor",
            outer,
            outer_pin,
            ROOT_NODE,
            true,
        )
        .await;
        written(&instance, &["vendor/sub/inner/c.txt"]);
        test_commit(&instance, "Nested").await;
        test_file_write(&instance.path.join("vendor/sub/inner/c.txt"), b"edited");
        test_file_write(&instance.path.join("other.txt"), b"edited");
        stage_all(&instance).await;
        let linked = [outer, inner];
        let before = Records::of(&instance.repository, &linked).await;

        let options = CommitOptions {
            link: alone.then(|| "vendor/sub/inner".to_string()),
            ..CommitOptions::new("Nested".into())
        };
        let outcome = outcome(
            stop,
            swept(stop, commit_with(&instance, options.clone())).await,
        );
        if alone && outcome == Outcome::Committed {
            let after = Records::of(&instance.repository, &linked).await;
            for (moved, was) in after.linked.iter().zip(&before.linked) {
                assert_ne!(moved, was, "the linked branch moved");
            }
            assert_ne!(
                after.staged, before.staged,
                "the parent stages the link's pin"
            );
        } else {
            assert_left(&instance, &linked, &before, outcome).await;
        }
        if outcome == Outcome::Cancelled {
            commit_with(&instance, options)
                .await
                .expect("the commit made again");
            let after = Records::of(&instance.repository, &linked).await;
            assert_ne!(after.linked[1], before.linked[1], "the inner branch moved");
        }
        outcome
    })
    .await
}

/// A commit through nested links stops at each check before it publishes the instance's revision,
/// with the branches of both linked repositories back at the latest each replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_through_nested_links_stopped_before_it_publishes_moves_both_branches_back() {
    let outcomes = sweep(|stop| commit_through_nested_links_stopped_at(stop, false)).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
}

/// A commit of a nested link alone stops at each check before the inner link's branch latest,
/// leaving every record as it was, and takes no cancel from there to the parent's staged anchor,
/// the commit of the outer repository, a walk with checks of its own, included.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_of_a_nested_link_alone_stops_only_before_its_branch_latest() {
    let outcomes = sweep(|stop| commit_through_nested_links_stopped_at(stop, true)).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
    assert!(outcomes.contains(&Outcome::Committed), "{outcomes:?}");
}
