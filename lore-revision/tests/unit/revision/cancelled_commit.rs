// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A commit stopped at each place it takes a cancel, where it finishes a commit cut short first,
//! and where it commits a merge, swept as [`crate::commit::cancel_tests`] sweeps a commit.

use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::revision::amend::AmendRevisionError;
use lore_revision::revision::amend::AmendRevisionOptions;
use lore_revision::revision::amend::amend_revision_boxed;

use super::instance::Instance;
use super::instance::commit;
use super::instance::create_branch;
use super::instance::current;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::write;
use super::interrupted_commit::commit_change;
use super::interrupted_commit::cut_short;
use crate::commit::cancel_tests::Outcome;
use crate::commit::cancel_tests::Records;
use crate::commit::cancel_tests::StoppedIn;
use crate::commit::cancel_tests::note_stop;
use crate::commit::cancel_tests::outcome;
use crate::commit::cancel_tests::outcome_of;
use crate::commit::cancel_tests::sweep;
use crate::commit::cancel_tests::swept;

const TREE: [&str; 3] = ["a.txt", "b.txt", "dir/c.txt"];

/// Runs `test` on an instance of [`run`] holding [`TREE`], answering the outcome it answers.
async fn outcome_on<F, Fut>(name: &str, test: F) -> Outcome
where
    F: FnOnce(Instance) -> Fut + Send + 'static,
    Fut: Future<Output = Outcome> + Send,
{
    let answered = Arc::new(parking_lot::Mutex::new(None));
    let answer = answered.clone();
    run(name, &TREE, move |instance| async move {
        *answer.lock() = Some(test(instance).await);
    })
    .await;
    answered.lock().take().expect("the test answers")
}

/// A commit of this instance cut short before its anchors reached disk, then a commit with nothing
/// staged after it, or an amend where `amends`, stopped at `stop`. A call stopped while it reads
/// what the intent names fails with `Cancelled` and leaves the intent and the anchors as the commit
/// cut short left them, which the call made again finishes. Once it writes it takes no cancel until
/// it has finished the commit cut short. A call cancelled from then on, at a check the sweep counts
/// inside that stretch or at its own first check, stops at its own first check, leaving that commit
/// finished and nothing of its own committed or amended.
async fn finishing_a_commit_cut_short_stopped_at(
    stop: usize,
    amends: bool,
    stopped_in: StoppedIn,
) -> Outcome {
    outcome_on("cancelled-commit-cut-short", move |instance| async move {
        let instance = &instance;
        let (parent, staged, committed) = commit_change(instance).await;
        cut_short(instance, committed, parent, staged).await;
        let before = Records::of(&instance.repository, &[]).await;

        let outcome = if amends {
            let amend = amend_revision_boxed(
                instance.repository.clone(),
                &instance.write_token,
                AmendRevisionOptions {
                    message: Some(String::from("Amended")),
                },
            );
            let swept = swept(stop, amend).await;
            note_stop(&stopped_in, swept.1);
            outcome_of(stop, swept, AmendRevisionError::is_cancelled)
        } else {
            let (finished, stopped_at, counted) = swept(stop, commit(instance, "Next")).await;
            note_stop(&stopped_in, stopped_at);
            let finished = finished.or_else(|error| {
                if error.is_nothing_staged() {
                    Ok(Hash::default())
                } else {
                    Err(error)
                }
            });
            outcome(stop, (finished, stopped_at, counted))
        };
        let left = Records::of(&instance.repository, &[]).await;
        if outcome == Outcome::Cancelled && left != before {
            assert_eq!(
                left.current(),
                committed,
                "the commit cut short is finished"
            );
            assert_eq!(left.intent(), Hash::default());
            return outcome;
        }
        if outcome == Outcome::Cancelled {
            assert_eq!(left, before);
            let error = commit(instance, "Again")
                .await
                .expect_err("the commit made again finishes the commit cut short");
            assert!(error.is_nothing_staged(), "{error}");
        }
        let finished = Records::of(&instance.repository, &[]).await;
        if amends && outcome != Outcome::Cancelled {
            assert_eq!(
                revision_state(instance, finished.current())
                    .await
                    .parent_self(),
                parent
            );
        } else {
            assert_eq!(
                finished.current(),
                committed,
                "the commit cut short is finished"
            );
        }
        outcome
    })
    .await
}

/// A commit after a commit cut short stops at each check while it reads what the intent names,
/// the walk comparing the staged state with the commit's among them, leaving the intent and the
/// anchors as they were, and, once it has finished that commit, at its own first check.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_finishing_a_commit_cut_short_stops_only_in_its_reads() {
    let stopped_in = StoppedIn::default();
    let outcomes =
        sweep(|stop| finishing_a_commit_cut_short_stopped_at(stop, false, stopped_in.clone()))
            .await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
    let stopped_in = stopped_in.lock();
    for file in [
        "lore-revision/src/state/diff.rs",
        "lore-revision/src/commit.rs",
    ] {
        assert!(
            stopped_in.contains(file),
            "stopped in {file}: {stopped_in:?}"
        );
    }
}

/// An amend after a commit cut short stops at each check while it reads what the intent names,
/// and, once it has finished that commit, before it loads the revision it amends.
#[tokio::test(flavor = "multi_thread")]
async fn an_amend_finishing_a_commit_cut_short_stops_only_in_its_reads() {
    let stopped_in = StoppedIn::default();
    let outcomes =
        sweep(|stop| finishing_a_commit_cut_short_stopped_at(stop, true, stopped_in.clone())).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
    assert!(
        stopped_in
            .lock()
            .contains("lore-revision/src/revision/amend.rs"),
        "{stopped_in:?}"
    );
}

/// A merge of a branch that edits `a.txt` into one that edits `b.txt`, left staged, committed and
/// stopped at `stop`. A cancelled commit leaves the merge staged and every record as it was, and
/// the commit made again commits the merge, with both branches' revisions as its parents.
async fn commit_of_a_merge_stopped_at(stop: usize) -> Outcome {
    outcome_on("cancelled-commit-merge", move |instance| async move {
        let instance = &instance;
        create_branch(instance, "feature").await;
        write(instance, "a.txt", "edited on the feature branch");
        stage(instance, &instance.path).await;
        let merged = commit(instance, "Feature")
            .await
            .expect("the feature commit");
        switch_to(instance, "main").await;
        write(instance, "b.txt", "edited on main");
        stage(instance, &instance.path).await;
        let parent = commit(instance, "Main").await.expect("the main commit");
        start_merge(instance, "feature", true)
            .await
            .expect("the merge is staged");
        let before = Records::of(&instance.repository, &[]).await;

        let outcome = outcome(stop, swept(stop, commit(instance, "Merge")).await);
        if outcome == Outcome::Cancelled {
            assert_eq!(Records::of(&instance.repository, &[]).await, before);
            commit(instance, "Merge")
                .await
                .expect("the commit made again");
        }
        let state = revision_state(instance, current(instance).await).await;
        assert_eq!(
            (state.parent_self(), state.parent_other()),
            (parent, merged),
            "the merge is committed"
        );
        outcome
    })
    .await
}

/// The commit of a staged merge stops at each check before it publishes the merge, leaving the
/// merge staged and every record as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_of_a_merge_stopped_before_it_publishes_leaves_the_merge_staged() {
    let outcomes = sweep(commit_of_a_merge_stopped_at).await;
    assert!(outcomes.contains(&Outcome::Cancelled), "{outcomes:?}");
}
