// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::collections::BTreeSet;
use std::panic::Location;
use std::sync::Arc;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::commit::CommitError;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;

use crate::helper::cancellable_test_execution;
use crate::helper::in_place;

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
    let (output, sweep) = swept_by(|call| test_util::start_sweep(call, stop), work).await;
    (output, sweep.stopped_at(), sweep.sites().len())
}

/// Runs `work` as a call under the sweep `start` starts on it, and answers what `work` answered
/// with the sweep, ended.
pub(crate) async fn swept_by<T>(
    start: impl FnOnce(&Cancellation) -> Arc<test_util::Sweep>,
    work: impl Future<Output = T>,
) -> (T, Arc<test_util::Sweep>) {
    let call = Cancellation::new();
    let sweep = start(&call);
    let output = in_place(LORE_CONTEXT.scope(cancellable_test_execution(call), work)).await;
    test_util::end_sweep(&sweep);
    (output, sweep)
}

/// Sweeps the history weave that `weave` runs, in a call of its own each time: counts the checks
/// for a cancel it makes in the weave's file, `lore-revision/src/commit.rs`, `checks` in all at
/// `sites` distinct places, then stops it at the last check made at each of those places, where it
/// fails with `Cancelled`. `checks` pins how many times each site checks, which `sites` alone does
/// not.
pub(crate) async fn assert_weave_stops_at_each_check<F, Fut>(weave: F, sites: usize, checks: usize)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), CommitError>>,
{
    let (woven, counting) = swept_by(|call| test_util::start_sweep(call, 0), weave()).await;
    woven.expect("the weave succeeds");
    let counted = counting.sites();
    let mut in_weave: Vec<_> = counted
        .iter()
        .copied()
        .filter(|site| std::path::Path::new(site.file()).ends_with("lore-revision/src/commit.rs"))
        .collect();
    assert_eq!(in_weave.len(), checks, "the weave's checks, of {counted:?}");
    in_weave.sort_by_key(|site| (site.line(), site.column()));
    let mut hits = Vec::new();
    for site in in_weave {
        match hits.last_mut() {
            Some((last, count)) if *last == site => *count += 1,
            _ => hits.push((site, 1)),
        }
    }
    assert_eq!(hits.len(), sites, "the weave's check sites, of {counted:?}");

    for (site, hit) in hits {
        let (woven, stopping) = swept_by(
            |call| test_util::start_sweep_at_hit(call, site, hit),
            weave(),
        )
        .await;
        assert_eq!(stopping.stopped_at(), Some(site));
        assert!(
            matches!(woven, Err(CommitError::Cancelled(_))),
            "stopped at {site}: {:?}",
            woven.err()
        );
    }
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
    pub(crate) current: (Hash, BranchId),
    pub(crate) staged: Option<Hash>,
    pub(crate) latest: Option<Hash>,
    pub(crate) intent: Hash,
    /// The latest of the instance's branch in each linked repository the test names.
    pub(crate) linked: Vec<Option<Hash>>,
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
