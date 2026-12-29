// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Cases on one line of history: every case's steps made together, one revision per step, each
//! checked against the model as it is committed, and the line's diffs and file histories checked
//! once the last step is committed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::commit::test_util::Renumbered;
use lore_revision::commit::test_util::Renumbering;
use lore_revision::commit::test_util::arm_renumbering;
use lore_revision::commit::test_util::take_renumbered;
use lore_revision::filter::FilterMode;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::node::NodeIDExt as _;
use lore_revision::state::State;
use lore_revision::state::diff_collect;

use super::cases::Armed;
use super::cases::Block;
use super::cases::Case;
use super::cases::Counters;
use super::cases::Names;
use super::cases::Op;
use super::cases::REUSED;
use super::cases::REUSED_AFTER_DELETE;
use super::cases::Step;
use super::cases::StepSet;
use super::cases::Subject;
use super::cases::deletions_first;
use super::checks;
use super::checks::Bindings;
use super::checks::MergeChanges;
use super::checks::StoredTrees;
use super::checks::Violations;
use super::checks::WeaveExceptions;
use super::coverage::Coverage;
use super::coverage::Shortfall;
use super::history;
use super::history::Revisions;
use super::instance::Instance;
use super::model::Change;
use super::model::Key;
use super::model::Tree;
use super::observe;
use super::observe::Observed;

/// A case of a line: its subject, whether the subject starts present, and its steps.
#[derive(Clone, Debug)]
pub struct LineCase {
    pub subject: Subject,
    pub present: bool,
    pub steps: Vec<Step>,
}

impl LineCase {
    /// A label of the case for findings.
    pub fn label(&self) -> String {
        format!(
            "{:?} {} {}",
            self.subject,
            if self.present { "present" } else { "absent" },
            self.steps
                .iter()
                .map(|step| step.label())
                .collect::<Vec<_>>()
                .join(" then ")
        )
    }
}

/// Every sequence of `length` steps of `set` of each subject, from a subject present and one
/// absent.
pub fn every_sequence(length: usize, set: StepSet) -> Vec<LineCase> {
    let mut cases = Vec::new();
    for subject in [Subject::File, Subject::Directory] {
        for present in [true, false] {
            let mut sequences: Vec<(bool, Vec<Step>)> = vec![(present, Vec::new())];
            for _ in 0..length {
                let mut longer = Vec::new();
                for (now, steps) in &sequences {
                    for step in set.steps(subject, *now) {
                        let after = step.applies(subject, *now).expect("A step that applies");
                        let mut extended = steps.clone();
                        extended.push(step);
                        longer.push((after, extended));
                    }
                }
                sequences = longer;
            }
            cases.extend(sequences.into_iter().map(|(_, steps)| LineCase {
                subject,
                present,
                steps,
            }));
        }
    }
    cases
}

/// `count` cases of `set`'s steps drawn from `rng`, each of one to four steps that apply in turn.
pub fn random_cases(rng: &mut super::rng::Rng, count: usize, set: StepSet) -> Vec<LineCase> {
    (0..count)
        .map(|_| {
            let subject = *rng.pick(&[Subject::File, Subject::Directory]);
            let present = rng.below(4) != 0;
            let mut now = present;
            let steps = (0..=rng.below(4))
                .map(|_| {
                    let step = *rng.pick(&set.steps(subject, now));
                    now = step.applies(subject, now).expect("A step that applies");
                    step
                })
                .collect();
            LineCase {
                subject,
                present,
                steps,
            }
        })
        .collect()
}

/// What a commit renumbered, each renumbering armed for it as the harness read it before the
/// commit, in the same order, and the block count of the staged tree it committed, past which each
/// block is one a renumbering added.
#[derive(Debug, Default)]
pub struct Committed {
    pub renumbered: Vec<Renumbered>,
    pub armed: Vec<ArmedAt>,
    pub staged_blocks: usize,
}

/// A renumbering armed for a commit, as the harness reads it apart from the test point's report:
/// the path it names, and the ID of the node at that path in the staged tree the commit commits.
#[derive(Debug)]
pub struct ArmedAt {
    pub path: String,
    pub node: Option<NodeID>,
}

/// The state of a line: the instance, the model's tree and the stored tree of its latest
/// revision, the destinations of the moves marked dirty since it, and everything the checks bound
/// and recorded.
pub struct Line {
    pub instance: Instance,
    /// The branch the instance is on, and the tree, the stored tree and the latest recorded
    /// revision of each other branch.
    pub branch: String,
    pub branches: HashMap<String, (Tree, Observed, Option<usize>)>,
    pub tree: Tree,
    pub observed: Observed,
    pub counters: Counters,
    pub bindings: Bindings,
    pub revisions: Revisions,
    pub stored: StoredTrees,
    pub latest: Option<usize>,
    pub dirty_moved: BTreeSet<String>,
}

impl Line {
    /// A new repository, named for `name`, with nothing committed.
    pub async fn create(name: &str) -> Line {
        Line {
            instance: Instance::create(name).await,
            branch: lore_revision::branch::DEFAULT_DEFAULT_NAME.to_string(),
            branches: HashMap::new(),
            tree: Tree::default(),
            observed: Observed::default(),
            counters: Counters::default(),
            bindings: Bindings::default(),
            revisions: Revisions::default(),
            stored: StoredTrees::default(),
            latest: None,
            dirty_moved: BTreeSet::new(),
        }
    }

    /// Creates branch `name` at the latest revision and switches to it.
    pub async fn create_branch(&mut self, name: &str) {
        self.instance.create_branch(name).await;
        self.branches.insert(
            self.branch.clone(),
            (self.tree.clone(), self.observed.clone(), self.latest),
        );
        self.branch = name.to_string();
    }

    /// Switches to branch `name`.
    pub async fn switch(&mut self, name: &str) {
        self.instance.switch_to(name).await;
        let (tree, observed, latest) = self
            .branches
            .remove(name)
            .expect("A branch the line created");
        let left = (
            std::mem::replace(&mut self.tree, tree),
            std::mem::replace(&mut self.observed, observed),
            std::mem::replace(&mut self.latest, latest),
        );
        self.branches
            .insert(std::mem::replace(&mut self.branch, name.to_string()), left);
    }

    /// The model's tree and the latest recorded revision of branch `name`.
    pub fn branch_tip(&self, name: &str) -> (&Tree, Option<usize>) {
        if name == self.branch {
            (&self.tree, self.latest)
        } else {
            let (tree, _, latest) = &self.branches[name];
            (tree, *latest)
        }
    }

    /// Makes `ops` in the working tree: each move staged as one or marked dirty, as it says, then
    /// the writes and removals. Notes the destination of each move marked dirty for the next
    /// commit's checks.
    pub async fn make(&mut self, ops: &[Op]) {
        for op in ops {
            match op {
                Op::Move(from, to) => self.instance.stage_move(from, to).await,
                Op::DirtyMove(from, to) => {
                    self.instance.dirty_move(from, to).await;
                    self.dirty_moved.insert(to.clone());
                }
                Op::Write(path, content) => self.instance.write(path, content),
                Op::Remove(path) => self.instance.remove(path),
            }
        }
    }

    /// Stages everything, checks the staged tree's diff against the current revision, commits
    /// with `renumberings` armed, and checks the revision against the model's `tree`. Answers what
    /// the commit renumbered.
    pub async fn commit(
        &mut self,
        label: &str,
        tree: Tree,
        renumberings: Vec<Renumbering>,
        violations: &mut Violations,
    ) -> Committed {
        self.instance.stage_all().await;
        let staged = self.instance.staged().await;
        let staged_hash = match staged {
            Some(staged) => staged,
            None => self.instance.current().await,
        };
        let staged_state = self.instance.state(staged_hash).await;
        if staged.is_some()
            && let Some(latest) = self.latest
        {
            let repository = self.instance.repository.clone();
            let current = self
                .instance
                .state(self.revisions.recorded[latest].revision)
                .await;
            let staged = staged_state.clone();
            let changes = diff_collect(
                repository.clone(),
                current,
                repository,
                staged,
                None,
                FilterMode::Full,
            )
            .await
            .expect("Failed to diff the staged tree");
            checks::diff(
                &format!("{label} staged"),
                &checks::model_staged_changes(&self.tree, &tree),
                &checks::lore_staged_changes(&changes),
                violations,
            );
        }
        let (staged_blocks, armed) = self.read_staged(&staged_state, &renumberings).await;
        arm_renumbering(self.instance.repository.id, renumberings);
        let revision = self
            .instance
            .commit(label)
            .await
            .expect("The commit succeeds");
        let renumbered = take_renumbered(self.instance.repository.id);
        self.record(label, revision, tree, violations).await;
        Committed {
            renumbered,
            armed,
            staged_blocks,
        }
    }

    /// Commits the staged merge of recorded revision `merged` with `renumberings` armed, staging
    /// nothing more, and checks the revision against the model's `tree`, which may record what
    /// `changes` allows. Answers what the commit renumbered, or `None` where the commit failed,
    /// which is a `merge` violation.
    pub async fn commit_merge(
        &mut self,
        label: &str,
        (tree, changes): (Tree, MergeChanges),
        renumberings: Vec<Renumbering>,
        merged: usize,
        violations: &mut Violations,
    ) -> Option<Committed> {
        let staged = self
            .instance
            .staged()
            .await
            .expect("A merge leaves a staged revision");
        let staged_state = self.instance.state(staged).await;
        let (staged_blocks, armed) = self.read_staged(&staged_state, &renumberings).await;
        arm_renumbering(self.instance.repository.id, renumberings);
        let committed = self.instance.commit(label).await;
        let renumbered = take_renumbered(self.instance.repository.id);
        let revision = match committed {
            Ok(revision) => revision,
            Err(error) => {
                violations.push("merge", format!("{label}: the commit failed: {error:?}"));
                return None;
            }
        };
        self.record_merge(label, revision, (tree, changes), merged, violations)
            .await;
        Some(Committed {
            renumbered,
            armed,
            staged_blocks,
        })
    }

    /// The block count of `state`, the staged tree a commit commits, and each of `renumberings` as
    /// that tree holds it: the path it names, and the ID of the node there, read before the
    /// commit's test point runs.
    async fn read_staged(
        &self,
        state: &State,
        renumberings: &[Renumbering],
    ) -> (usize, Vec<ArmedAt>) {
        let blocks = state
            .tree(self.instance.repository.clone())
            .await
            .expect("Failed to read the staged tree")
            .block_count as usize;
        let mut armed = Vec::with_capacity(renumberings.len());
        for renumbering in renumberings {
            let node = state
                .find_node_link(self.instance.repository.clone(), &renumbering.path)
                .await
                .ok()
                .map(|link| link.node)
                .filter(|node| node.is_valid_node_id());
            armed.push(ArmedAt {
                path: renumbering.path.clone(),
                node,
            });
        }
        (blocks, armed)
    }

    /// Records `revision`, committed on the line's latest revision with `tree`, and checks it
    /// against the model: its tree, its structure, its delta, its history pointers and its diff
    /// from its first parent. The moves marked dirty since the last revision are those it
    /// committed.
    pub async fn record(
        &mut self,
        label: &str,
        revision: Hash,
        tree: Tree,
        violations: &mut Violations,
    ) {
        let dirty_moved = std::mem::take(&mut self.dirty_moved);
        let (state, observed, index) = self.store(label, revision, &tree, None, violations).await;
        if let Some(parent) = self.latest {
            let delta = observe::delta(&self.instance.repository, &state).await;
            checks::commit_delta(
                label,
                (&self.tree, &self.observed),
                (&tree, &observed),
                &dirty_moved,
                &delta,
                violations,
            );
            self.check_first_parent_diff(label, (parent, state), &tree, violations)
                .await;
        }
        self.check_weave(
            label,
            index,
            (&tree, &observed),
            BTreeSet::new(),
            violations,
        )
        .await;
        self.advance(tree, observed, index);
    }

    /// [`Self::record`] for a merge of recorded revision `merged`, whose delta may record what
    /// `changes` allows, and whose files at a path where `merged` holds another file may point on
    /// the second-parent line to that file ([`WeaveExceptions::by_path`]).
    pub async fn record_merge(
        &mut self,
        label: &str,
        revision: Hash,
        (tree, changes): (Tree, MergeChanges),
        merged: usize,
        violations: &mut Violations,
    ) {
        let (state, observed, index) = self
            .store(label, revision, &tree, Some(merged), violations)
            .await;
        let parent = self.latest.expect("A merge has a first parent");
        let delta = observe::delta(&self.instance.repository, &state).await;
        self.revisions.recorded[index].recorded_tracked = checks::merge_delta(
            label,
            (&self.tree, &self.observed),
            (&tree, &observed),
            &changes,
            &delta,
            violations,
        );
        self.check_first_parent_diff(label, (parent, state), &tree, violations)
            .await;
        let second = &self.revisions.recorded[merged].tree;
        let by_path = tree
            .files
            .iter()
            .filter(|(path, file)| {
                second
                    .files
                    .get(*path)
                    .is_some_and(|other| other.key != file.key)
            })
            .map(|(path, _)| path.clone())
            .collect();
        self.check_weave(label, index, (&tree, &observed), by_path, violations)
            .await;
        self.advance(tree, observed, index);
    }

    /// Reads the stored tree of `revision`, committed on the line's latest revision with `tree`
    /// and merging recorded revision `merged` where it is a merge, checks the tree and its
    /// structure, and records the revision. Answers its state, its stored tree and its index.
    async fn store(
        &mut self,
        label: &str,
        revision: Hash,
        tree: &Tree,
        merged: Option<usize>,
        violations: &mut Violations,
    ) -> (Arc<State>, Observed, usize) {
        let repository = self.instance.repository.clone();
        let state = self.instance.state(revision).await;
        let observed = observe::observe(&repository, &state).await;
        checks::tree(label, tree, &observed, &mut self.bindings, violations);
        super::structure::check(label, &repository, &state, violations).await;
        let index = self
            .revisions
            .push(revision, tree.clone(), self.latest, merged);
        (state, observed, index)
    }

    /// Checks the diff of `state` from recorded revision `parent`, its first parent, against the
    /// model's changes from the line's tree to `tree`.
    async fn check_first_parent_diff(
        &self,
        label: &str,
        (parent, state): (usize, Arc<State>),
        tree: &Tree,
        violations: &mut Violations,
    ) {
        let repository = self.instance.repository.clone();
        let parent_state = self
            .instance
            .state(self.revisions.recorded[parent].revision)
            .await;
        let changes = diff_collect(
            repository.clone(),
            parent_state,
            repository,
            state,
            None,
            FilterMode::Full,
        )
        .await
        .expect("Failed to diff the revision against its first parent");
        checks::diff(
            &format!("{label} diff"),
            &checks::model_file_changes(&self.tree, tree),
            &checks::lore_file_changes(&changes),
            violations,
        );
    }

    /// Checks the history pointers of recorded revision `index`, whose model tree is `tree` and
    /// stored tree `observed`, against the model ([`checks::weave`]), its files at the paths of
    /// `by_path` excepted on the second-parent line.
    async fn check_weave(
        &mut self,
        label: &str,
        index: usize,
        (tree, observed): (&Tree, &Observed),
        by_path: BTreeSet<String>,
        violations: &mut Violations,
    ) {
        let mut expected: [BTreeMap<String, Hash>; 2] = Default::default();
        let mut exceptions = WeaveExceptions {
            by_path,
            ..WeaveExceptions::default()
        };
        for (path, file) in &tree.files {
            if let Some(revision) = self.revisions.first_parent_pointer(index, file.key) {
                expected[0].insert(path.clone(), revision);
            }
            if !exceptions.by_path.contains(path)
                && let Some(revision) = self.revisions.second_parent_pointer(index, file.key)
            {
                expected[1].insert(path.clone(), revision);
            }
            if matches!(
                self.revisions.change(index, file.key),
                Some(Change::Add { .. })
            ) {
                exceptions.added.insert(path.clone());
                if self.revisions.added_from_second_parent(index, file.key) {
                    exceptions.added_from_second_parent.insert(path.clone());
                }
            }
        }
        checks::weave(
            label,
            &self.instance.repository,
            observed,
            (&expected, &exceptions),
            &mut self.stored,
            violations,
        )
        .await;
    }

    /// Makes recorded revision `index`, with `tree` and its stored tree `observed`, the line's
    /// latest.
    fn advance(&mut self, tree: Tree, observed: Observed, index: usize) {
        self.tree = tree;
        self.observed = observed;
        self.latest = Some(index);
    }

    /// Checks the history of each path the latest recorded revision moved a file away from or
    /// deleted a file at and holds nothing at: the history of that file, as a walk from that path
    /// finds it in the first parent and follows it into the revision.
    pub async fn check_vacated(&self, violations: &mut Violations) {
        let Some(index) = self.latest else {
            return;
        };
        let recorded = &self.revisions.recorded[index];
        let vacated: BTreeMap<&str, (Key, &str)> = recorded
            .changes
            .values()
            .filter_map(|change| match change {
                Change::Move { from, key, .. } => Some((from.as_str(), (*key, "moved away"))),
                Change::Delete { path, key } => Some((path.as_str(), (*key, "deleted"))),
                _ => None,
            })
            .filter(|(path, _)| !recorded.tree.files.contains_key(*path))
            .collect();
        for (path, (key, how)) in vacated {
            let expected = self.revisions.expected_history(index, key);
            let found = history::file_history(&self.instance, recorded.revision, path).await;
            checks::history(
                &format!("history of {path}, {how}"),
                &expected,
                &found,
                violations,
            );
        }
    }

    /// Checks the diff between recorded revisions `from` and `to` against the model's.
    pub async fn check_span(&self, from: usize, to: usize, violations: &mut Violations) {
        let repository = self.instance.repository.clone();
        let (from_recorded, to_recorded) =
            (&self.revisions.recorded[from], &self.revisions.recorded[to]);
        let changes = diff_collect(
            repository.clone(),
            self.instance.state(from_recorded.revision).await,
            repository.clone(),
            self.instance.state(to_recorded.revision).await,
            None,
            FilterMode::Full,
        )
        .await
        .expect("Failed to diff two revisions");
        checks::diff(
            &format!("span {from}..{to}"),
            &checks::model_file_changes(&from_recorded.tree, &to_recorded.tree),
            &checks::lore_file_changes(&changes),
            violations,
        );
    }
}

/// Runs `cases` on one line of history in a repository named for `name`: the cases' starting
/// files committed, then their fillers deleted, then each step of every case in one commit.
/// Every revision is checked as it is committed, and the history of each path it moved a file
/// away from or deleted a file at; the diffs between every pair of revisions from the setup on,
/// and the history of every file of the cases, at the end.
pub async fn run(
    name: &str,
    cases: &[LineCase],
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let mut line = Line::create(name).await;
    let (mut tree, mut states) = line
        .start(
            &cases
                .iter()
                .map(|case| (case.subject, case.present))
                .collect::<Vec<_>>(),
            violations,
        )
        .await;
    let first = line.latest.expect("The setup is recorded");

    let steps = cases.iter().map(|case| case.steps.len()).max().unwrap_or(0);
    for index in 0..steps {
        let mut ops = Vec::new();
        let mut renumberings = Vec::new();
        let mut asked: Vec<(usize, Step, Armed)> = Vec::new();
        for (case, state) in cases.iter().zip(states.iter_mut()) {
            let Some(&step) = case.steps.get(index) else {
                continue;
            };
            if let Some(armed) = state.apply(
                step,
                Names::of("l", index),
                &mut tree,
                &mut line.counters,
                &mut ops,
                &mut renumberings,
                &line.observed,
            ) {
                asked.push((state.id, step, armed));
            }
        }
        line.make(&ops).await;
        let renumberings = deletions_first(renumberings, &mut asked);
        let committed = line
            .commit(
                &format!("step {index}"),
                tree.clone(),
                renumberings,
                violations,
            )
            .await;
        line.check_vacated(violations).await;
        record_renumberings(
            &asked,
            (&committed, &line.observed),
            "",
            coverage,
            violations,
        );
    }

    let last = line.latest.expect("A revision is recorded");
    for from in first..last {
        for to in from + 1..=last {
            line.check_span(from, to, violations).await;
        }
    }
    check_case_histories(&line, &states, last, violations).await;
}

impl Line {
    /// Commits the starting files of a case for each of `cases`, a subject and whether it starts
    /// present, then deletes their fillers, so most blocks have a free slot. Answers the model's
    /// tree and the cases.
    pub async fn start(
        &mut self,
        cases: &[(Subject, bool)],
        violations: &mut Violations,
    ) -> (Tree, Vec<Case>) {
        let mut tree = Tree::default();
        let mut ops = Vec::new();
        let states: Vec<Case> = cases
            .iter()
            .enumerate()
            .map(|(id, &(subject, present))| Case::new(id, subject, present))
            .collect();
        for case in &states {
            case.start(&mut tree, &mut self.counters, &mut ops);
        }
        self.make(&ops).await;
        self.commit("start", tree.clone(), Vec::new(), violations)
            .await;

        let mut ops = Vec::new();
        for case in &states {
            let filler = Case::filler(case.id);
            tree.files.remove(&filler);
            ops.push(Op::Remove(filler));
        }
        self.make(&ops).await;
        self.commit("setup", tree.clone(), Vec::new(), violations)
            .await;
        (tree, states)
    }
}

/// Records what `committed` renumbered for each step of `asked`, a case's ID, its step and what
/// the step armed ([`record_renumbering`]), the deletions among them leaving the slots a
/// neighbor may take, against `observed`, the stored tree of the revision committed.
pub fn record_renumberings(
    asked: &[(usize, Step, Armed)],
    (committed, observed): (&Committed, &Observed),
    prefix: &str,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let deleted: BTreeSet<NodeID> = asked
        .iter()
        .flat_map(|(_, _, armed)| armed.left.iter().copied())
        .collect();
    for (id, step, armed) in asked {
        record_renumbering(
            (*id, *step, armed),
            (committed, observed, &deleted),
            prefix,
            coverage,
            violations,
        );
    }
}

/// Counts what `committed` renumbered for case `id` against what `step` asked, the renumberings
/// `armed` names, under names that start with `prefix`. A renumbering of the subject counts as made
/// only where its report holds ([`stored_as`]) and its new ID is in a slot of the kind asked: of
/// the node's block for [`Block::Same`], of another block for [`Block::Other`], of a block the
/// renumberings added, past the staged tree's, for [`Block::Fresh`]; either failure is a `harness`
/// violation, as are the report of a renumbering left out that fails ([`left_out_as`]) and a
/// renumbering into a fresh block left out, as the commit takes a slot of the block it added last
/// while that has room, else adds a block. A neighbor that took another slot than the one the
/// subject's last renumbering left, or where the commit left that renumbering out, a slot of
/// another block than the one its node stands in, or after the subject's deletion, another slot
/// than one the commit freed (one its deletions of the subjects in `deleted` left, or one a
/// renumbering before the neighbor's left whose report [`holds`]) in the block [`Case::arm`] asked
/// for ([`Armed::reuse_block`]), is a shortfall. Every renumbering of the step is noted under its
/// kind (`prefix`, the subject, the step's label and the node it moves, or `neighbor` for the
/// neighbor's), with whether it was made ([`Coverage::ask`]); the neighbor's counts as made only
/// where it reused the slot asked for. A renumbering into the node's block or another block that
/// the commit left out, whose report holds, is a shortfall marked [`Shortfall::no_free_slot`]. A
/// step counts under `renumbered <slot>` only where the commit made all of its renumberings, and a
/// neighbor in the block a left-out node stands in counts as no reuse. Where the subject's last
/// renumbering fails, in its report, left out of a fresh block or, reported as made, in the kind of
/// its slot, where the neighbor's own report fails, or after a deletion the neighbor took the slot
/// of a renumbering before it whose report fails ([`report_holds`]), the neighbor counts as no
/// reuse and raises no shortfall, as the `harness` violation reports the fault.
/// A block's latest freed slot is the one a grab takes, and the neighbors of deletions are
/// renumbered first ([`deletions_first`]), so a neighbor takes the slot of a deletion in its block
/// unless a neighbor before it moved out of that block.
pub fn record_renumbering(
    (id, step, armed): (usize, Step, &Armed),
    (committed, observed, deleted): (&Committed, &Observed, &BTreeSet<NodeID>),
    prefix: &str,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let label = format!("{}: {prefix}{}", Case::root(id), step.label());
    let kind = format!("{prefix}{:?} {}", armed.subject, step.label());
    let mut next = armed.at;
    let mut left = None;
    let mut stands = None;
    let mut skipped = false;
    let mut failed = false;
    for &(node, block) in step.slot.renumberings() {
        let Some(done) = committed.renumbered.get(next) else {
            violations.push("harness", format!("{label}: no renumbering recorded"));
            return;
        };
        next += 1;
        let Some(to) = done.to else {
            coverage.ask(format!("{kind} {node:?}"), false);
            if !left_out_as(
                observed,
                (committed.armed.get(next - 1), done),
                &label,
                violations,
            ) {
                (left, stands, skipped, failed) = (None, None, true, true);
                continue;
            }
            if block == Block::Fresh {
                violations.push(
                    "harness",
                    format!(
                        "{label}: the renumbering of {} into a fresh block was left out, though \
                         the commit takes a slot of the block it added last while that has room, \
                         else adds a block",
                        done.path
                    ),
                );
                (left, stands, skipped, failed) = (None, None, true, true);
                continue;
            }
            let reason = if block == Block::Same {
                "its block could give up no slot"
            } else {
                "no other block could give up a slot"
            };
            coverage.fall_short(
                format!("{prefix}skipped {:?}", step.slot),
                Shortfall {
                    detail: format!(
                        "{label}: the renumbering of {} was left out, as {reason}",
                        done.path
                    ),
                    no_free_slot: true,
                },
                violations,
            );
            (left, stands, skipped, failed) = (None, Some(done.from), true, false);
            continue;
        };
        let made = stored_as(
            observed,
            (committed.armed.get(next - 1), done),
            to,
            &label,
            violations,
        ) && {
            let (from_block, to_block) = (NodeBlock::index(done.from), NodeBlock::index(to));
            let fits = match block {
                Block::Same => to_block == from_block,
                Block::Other => to_block != from_block,
                Block::Fresh => to_block >= committed.staged_blocks,
            };
            if !fits {
                violations.push(
                    "harness",
                    format!(
                        "{label}: renumbered {} from {} to {to}, in block {to_block} of {} staged",
                        done.path, done.from, committed.staged_blocks
                    ),
                );
            }
            fits
        };
        coverage.ask(format!("{kind} {node:?}"), made);
        skipped |= !made;
        failed = !made;
        (left, stands) = (Some(done.from), None);
    }
    if step.renumbers() && !skipped {
        coverage.count(format!("{prefix}renumbered {:?}", step.slot));
    }
    if !step.reuse {
        return;
    }
    let Some(neighbor) = committed.renumbered.get(next) else {
        violations.push(
            "harness",
            format!("{label}: no renumbering of the neighbor recorded"),
        );
        return;
    };
    let mut unheld_before = false;
    let (reused, wanted) = if let Some(stands) = stands {
        let block = NodeBlock::index(stands);
        (
            neighbor.to.is_some_and(|to| NodeBlock::index(to) == block),
            format!("a slot of the block of node {stands}, whose renumbering was left out"),
        )
    } else if let Some(left) = left {
        (
            neighbor.to == Some(left),
            format!("the slot of node {left}"),
        )
    } else {
        let in_block = neighbor
            .to
            .is_some_and(|to| Some(NodeBlock::index(to)) == armed.reuse_block);
        let before = &committed.renumbered[..next];
        let renumbered_before = before
            .iter()
            .enumerate()
            .filter(|(index, done)| holds(observed, (committed.armed.get(*index), done)))
            .any(|(_, done)| neighbor.to == Some(done.from));
        unheld_before = before.iter().enumerate().any(|(index, done)| {
            let armed = committed.armed.get(index);
            !report_holds(observed, (armed, done))
                && (neighbor.to == Some(done.from)
                    || armed.is_some_and(|armed| armed.node.is_some() && neighbor.to == armed.node))
        });
        (
            in_block && (neighbor.to.is_some_and(|to| deleted.contains(&to)) || renumbered_before),
            format!(
                "a slot of block {}, the block of its subject's {:?}, that the commit's deletions \
                 or a renumbering before it left",
                armed
                    .reuse_block
                    .map_or_else(|| "none".to_string(), |block| block.to_string()),
                armed.left
            ),
        )
    };
    let left_out = neighbor.to.is_none();
    let reported = match neighbor.to {
        Some(to) => stored_as(
            observed,
            (committed.armed.get(next), neighbor),
            to,
            &label,
            violations,
        ),
        None => left_out_as(
            observed,
            (committed.armed.get(next), neighbor),
            &label,
            violations,
        ),
    };
    if !reported || failed || unheld_before {
        coverage.ask(format!("{kind} neighbor"), false);
        return;
    }
    coverage.ask(format!("{kind} neighbor"), stands.is_none() && reused);
    if reused {
        if stands.is_none() {
            coverage.count(format!(
                "{prefix}{}",
                if left.is_some() {
                    REUSED
                } else {
                    REUSED_AFTER_DELETE
                }
            ));
        }
        return;
    }
    let (name, detail) = if left_out {
        (
            "reuse skipped",
            format!(
                "{label}: the renumbering of the neighbor {} was left out, as the block it asked for \
                 could give up no slot, wanting {wanted}",
                neighbor.path
            ),
        )
    } else {
        (
            "reuse missed",
            format!(
                "{label}: the neighbor {} took {:?}, not {wanted}",
                neighbor.path, neighbor.to
            ),
        )
    };
    coverage.fall_short(
        format!("{prefix}{name}"),
        Shortfall {
            detail,
            no_free_slot: left_out,
        },
        violations,
    );
}

/// Whether the report `done` is one of the renumbering `armed` names: it names the path `armed`
/// names and, as the node's ID before, the ID the harness read there in the staged tree.
fn reports_armed(armed: Option<&ArmedAt>, done: &Renumbered) -> bool {
    armed.is_some_and(|armed| armed.path == done.path && armed.node == Some(done.from))
}

/// [`reports_armed`], with a `harness` violation of `label` where it fails.
fn reported_as_armed(
    armed: Option<&ArmedAt>,
    done: &Renumbered,
    label: &str,
    violations: &mut Violations,
) -> bool {
    if reports_armed(armed, done) {
        return true;
    }
    let detail = match armed {
        Some(armed) if armed.path != done.path => {
            format!("names {}, not the path armed, {}", done.path, armed.path)
        }
        Some(armed) => format!(
            "gives {} as the node's ID before, but the staged tree held {} at {}",
            done.from,
            armed
                .node
                .map_or_else(|| "no node".to_string(), |node| node.to_string()),
            done.path
        ),
        None => format!("names {}, for which nothing was armed", done.path),
    };
    violations.push(
        "harness",
        format!("{label}: the test point's report {detail}"),
    );
    false
}

/// Whether the stored tree `observed` of the revision committed holds the node at the path `done`
/// names under the ID `id`.
fn stores(observed: &Observed, done: &Renumbered, id: NodeID) -> bool {
    observed.nodes.get(&done.path).map(|node| node.id) == Some(id)
}

/// Whether the report `done` of a renumbering made is one of the renumbering `armed` names
/// ([`reports_armed`]) and the stored tree `observed` of the revision committed holds it: the node
/// at the path has the ID `done` reports, another than its ID before.
fn holds(observed: &Observed, (armed, done): (Option<&ArmedAt>, &Renumbered)) -> bool {
    reports_armed(armed, done)
        && done
            .to
            .is_some_and(|to| to != done.from && stores(observed, done, to))
}

/// Whether the report `done` holds: [`holds`] for a renumbering made, and for one left out, a
/// report of the renumbering `armed` names whose node the stored tree `observed` holds at the path
/// under its ID before.
fn report_holds(observed: &Observed, (armed, done): (Option<&ArmedAt>, &Renumbered)) -> bool {
    match done.to {
        Some(_) => holds(observed, (armed, done)),
        None => reports_armed(armed, done) && stores(observed, done, done.from),
    }
}

/// [`report_holds`] for the report `done` of a renumbering left out, with a `harness` violation of
/// `label` where it fails.
fn left_out_as(
    observed: &Observed,
    (armed, done): (Option<&ArmedAt>, &Renumbered),
    label: &str,
    violations: &mut Violations,
) -> bool {
    if !reported_as_armed(armed, done, label, violations) {
        return false;
    }
    if stores(observed, done, done.from) {
        return true;
    }
    violations.push(
        "harness",
        format!(
            "{label}: the test point reported the renumbering of {} from {} as left out, but \
             the stored revision holds {} there",
            done.path,
            done.from,
            observed
                .nodes
                .get(&done.path)
                .map_or_else(|| "no node".to_string(), |node| node.id.to_string())
        ),
    );
    false
}

/// [`holds`] for the report `done` of a renumbering made, to `to`, with a `harness` violation of
/// `label` where it fails.
fn stored_as(
    observed: &Observed,
    (armed, done): (Option<&ArmedAt>, &Renumbered),
    to: NodeID,
    label: &str,
    violations: &mut Violations,
) -> bool {
    if !reported_as_armed(armed, done, label, violations) {
        return false;
    }
    if to != done.from && stores(observed, done, to) {
        return true;
    }
    let detail = if to == done.from {
        format!("{to}, its own ID")
    } else {
        format!(
            "{to}, but the stored revision holds {} there",
            observed
                .nodes
                .get(&done.path)
                .map_or_else(|| "no node".to_string(), |node| node.id.to_string())
        )
    };
    violations.push(
        "harness",
        format!(
            "{label}: the test point reported the renumbering of {} from {} to {detail}",
            done.path, done.from
        ),
    );
    false
}

/// Checks the history from recorded revision `last` of the files of each case of `states`: those
/// its subject holds, or where the subject was deleted, those it last held, its neighbor and the
/// file of its other directory.
pub async fn check_case_histories(
    line: &Line,
    states: &[Case],
    last: usize,
    violations: &mut Violations,
) {
    let mut keys_by_path: BTreeMap<String, Key> = BTreeMap::new();
    for state in states {
        let mut files = state.subject_files(&state.path);
        files.push(Case::neighbor(state.id));
        files.push(Case::other(state.id));
        for path in files {
            let key = line.revisions.recorded[last]
                .tree
                .files
                .get(&path)
                .map(|file| file.key)
                .or_else(|| last_key_at(&line.revisions, last, &path));
            if let Some(key) = key {
                keys_by_path.insert(path, key);
            }
        }
    }
    check_histories_of(line, last, keys_by_path, violations).await;
}

/// Checks the history from recorded revision `last` of each file `files` names by path and
/// identity.
pub async fn check_histories_of(
    line: &Line,
    last: usize,
    files: BTreeMap<String, Key>,
    violations: &mut Violations,
) {
    let revision = line.revisions.recorded[last].revision;
    for (path, key) in files {
        let expected = line.revisions.expected_history(last, key);
        let label = format!("history of {path}");
        let found = line.revisions.without_tracked_unchanged(
            key,
            history::file_history(&line.instance, revision, &path).await,
            &label,
            violations,
        );
        checks::history(&label, &expected, &found, violations);
    }
}

/// The file a revision up to `last` last held at `path`, where `last` holds none there.
fn last_key_at(revisions: &Revisions, last: usize, path: &str) -> Option<Key> {
    let mut at = Some(last);
    while let Some(index) = at {
        if let Some(file) = revisions.recorded[index].tree.files.get(path) {
            return Some(file.key);
        }
        at = revisions.recorded[index].parent;
    }
    None
}
