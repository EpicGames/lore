// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Cases on two branches from one merge base: each case's step on the source branch and its step
//! on the target branch made together, one commit per branch, then one branch merged into the
//! other, by `lore branch merge` with its conflicts resolved and its subject renumbered as its
//! case asks, or by the server's fast-forward merge, and the merge checked against the model.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use lore_base::types::Context;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::commit::merge_tree_changes_stacked_in_debug;
use lore_revision::filter::FilterMode;
use lore_revision::revision::SOURCE_FILTER_THRESHOLD;
use lore_revision::revision::diff3_collect_stacked_in_debug;
use lore_revision::state::State;
use lore_revision::state::diff_collect;

use super::cases;
use super::cases::Armed;
use super::cases::Case;
use super::cases::Counters;
use super::cases::Names;
use super::cases::Op;
use super::cases::Step;
use super::cases::StepSet;
use super::cases::Subject;
use super::cases::deletions_first;
use super::checks;
use super::checks::MergeChanges;
use super::checks::Violations;
use super::coverage::Coverage;
use super::coverage::Shortfall;
use super::linear::Line;
use super::linear::check_histories_of;
use super::linear::record_renumberings;
use super::model;
use super::model::File;
use super::model::Key;
use super::model::Resolution;
use super::model::Tree;
use super::rng::Rng;

/// The branch the source steps are committed on.
const SOURCE: &str = "source";

/// The prefix of the coverage counters of the merges' own renumberings.
pub const MERGE_PREFIX: &str = "merge ";

/// The coverage counter of a merge whose merged branch's changes from the merge base number
/// [`SOURCE_FILTER_THRESHOLD`] or more, without the changes of a file's ID alone
/// ([`count_merged_branch_changes`]).
pub const MERGED_BRANCH_CHANGES_REACH_THRESHOLD: &str = "merged branch changes reach threshold";

/// The coverage counter of a merge whose merged branch's changes from the merge base number fewer
/// than [`SOURCE_FILTER_THRESHOLD`], with the changes of a file's ID alone
/// ([`count_merged_branch_changes`]).
pub const MERGED_BRANCH_CHANGES_BELOW_THRESHOLD: &str = "merged branch changes below threshold";

/// The coverage counter of a merge whose merged branch's changes from the merge base number
/// [`SOURCE_FILTER_THRESHOLD`] or more only with the changes of a file's ID alone, which a merge
/// leaves out where an earlier merge kept them ([`count_merged_branch_changes`]).
const MERGED_BRANCH_CHANGES_MAY_REACH_THRESHOLD: &str = "merged branch changes may reach threshold";

/// The directory of the files a branch adds beside the cases ([`pad`]).
const PADDING: &str = "wide";

/// How a merge case's conflicts are resolved: every way, for a case whose merge conflicts.
pub const RESOLUTIONS: [Resolution; 3] = [Resolution::Mine, Resolution::Theirs, Resolution::Edited];

/// A case of a merge: its subject, whether the subject is in the merge base, its step on each
/// branch, whether the two steps move it alike, putting it at one path, and edit it alike, giving
/// it one content, how its conflicts are resolved, and the step the merge's commit takes, which
/// keeps the subject and may renumber it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeCase {
    pub subject: Subject,
    pub present: bool,
    pub source: Step,
    pub target: Step,
    pub moved_alike: bool,
    pub edited_alike: bool,
    pub resolution: Resolution,
    pub merge: Step,
}

impl MergeCase {
    /// A label of the case for findings.
    pub fn label(&self) -> String {
        format!(
            "{:?} {} source {} target {}{}{} {:?}{}",
            self.subject,
            if self.present { "present" } else { "absent" },
            self.source.label(),
            self.target.label(),
            if self.moved_alike { " moved alike" } else { "" },
            if self.edited_alike {
                " edited alike"
            } else {
                ""
            },
            self.resolution,
            if self.merge == Step::KEEP {
                String::new()
            } else {
                format!(" merge {}", self.merge.label())
            },
        )
    }

    /// The case with its merge renumbering nothing.
    fn unrenumbered(self) -> MergeCase {
        MergeCase {
            merge: Step::KEEP,
            ..self
        }
    }

    /// The names the step of the branch tagged `tag` gives what it makes: the tag shared by both
    /// branches for what the case moves or edits alike.
    fn names(self, tag: &str) -> Names<'_> {
        Names {
            moves: if self.moved_alike { "m" } else { tag },
            edits: if self.edited_alike { "m" } else { tag },
            index: 0,
        }
    }
}

/// Every pair of `set`'s steps on the two branches, of each subject, from a subject in the merge
/// base and from one not, moved and edited alike where both steps move or edit it, and apart,
/// resolved every way where the model's merge has conflicts and once where it has none, its merge
/// renumbering nothing; and every pair of steps that renumber nothing with each of the set's
/// renumberings of the merge's commit, where the merge leaves the node to renumber.
pub fn every_pair(set: StepSet) -> Vec<MergeCase> {
    let mut cases = Vec::new();
    for subject in [Subject::File, Subject::Directory] {
        let merge_steps: Vec<Step> = set
            .merge_steps(subject)
            .into_iter()
            .filter(|step| *step != Step::KEEP)
            .collect();
        for present in [true, false] {
            let steps = set.steps(subject, present);
            for &source in &steps {
                for &target in &steps {
                    for (moved_alike, edited_alike) in alike_ways(source, target) {
                        let first = MergeCase {
                            subject,
                            present,
                            source,
                            target,
                            moved_alike,
                            edited_alike,
                            resolution: Resolution::Mine,
                            merge: Step::KEEP,
                        };
                        let resolutions = if alone(&first).conflicts.is_empty() {
                            &RESOLUTIONS[..1]
                        } else {
                            &RESOLUTIONS[..]
                        };
                        for &resolution in resolutions {
                            let case = MergeCase {
                                resolution,
                                ..first
                            };
                            cases.push(case);
                            if source.renumbers()
                                || target.renumbers()
                                || source.reuse
                                || target.reuse
                            {
                                continue;
                            }
                            let merged = alone(&case).tree;
                            cases.extend(
                                merge_steps
                                    .iter()
                                    .map(|&merge| MergeCase { merge, ..case })
                                    .filter(|case| merge_applies(case, &merged)),
                            );
                        }
                    }
                }
            }
        }
    }
    cases
}

/// Whether the two steps of a pair are made apart, and alike where they can be: each way of
/// moving them alike and editing them alike the steps take.
fn alike_ways(source: Step, target: Step) -> Vec<(bool, bool)> {
    let moved = if moves_alike(source, target) {
        &[false, true][..]
    } else {
        &[false][..]
    };
    let edited = if source.action.edits() && target.action.edits() {
        &[false, true][..]
    } else {
        &[false][..]
    };
    moved
        .iter()
        .flat_map(|&moved| edited.iter().map(move |&edited| (moved, edited)))
        .collect()
}

/// Whether the two steps move their subject the same way, so the same name puts it at one path.
fn moves_alike(source: Step, target: Step) -> bool {
    (source.action.moves_within() && target.action.moves_within())
        || (source.action == cases::Action::MoveAcross
            && target.action == cases::Action::MoveAcross)
}

/// `count` pairs of `set`'s steps drawn from `rng`, each with a merge step drawn from those that
/// apply to what the merge leaves.
pub fn random_pairs(rng: &mut Rng, count: usize, set: StepSet) -> Vec<MergeCase> {
    (0..count)
        .map(|_| {
            let subject = *rng.pick(&[Subject::File, Subject::Directory]);
            let present = rng.below(4) != 0;
            let steps = set.steps(subject, present);
            let (source, target) = (*rng.pick(&steps), *rng.pick(&steps));
            let (moved_alike, edited_alike) = *rng.pick(&alike_ways(source, target));
            let case = MergeCase {
                subject,
                present,
                source,
                target,
                moved_alike,
                edited_alike,
                resolution: *rng.pick(&RESOLUTIONS),
                merge: Step::KEEP,
            };
            let merged = alone(&case).tree;
            let merges: Vec<Step> = set
                .merge_steps(subject)
                .into_iter()
                .filter(|&merge| merge_applies(&MergeCase { merge, ..case }, &merged))
                .collect();
            MergeCase {
                merge: *rng.pick(&merges),
                ..case
            }
        })
        .collect()
}

/// Whether the merge's step of `case` applies to `merged`, what the merge leaves: it renumbers
/// nothing, or the nodes it renumbers are there.
fn merge_applies(case: &MergeCase, merged: &Tree) -> bool {
    if !case.merge.renumbers() && !case.merge.reuse {
        return true;
    }
    let state = Case::new(0, case.subject, true);
    match state.subject_in(merged) {
        Some(path) if case.merge.slot.renumbers_first_file() => merged
            .files
            .contains_key(&state.subject_files(&path).remove(0)),
        Some(_) => true,
        None => false,
    }
}

/// What the model merges `case` to alone, as case 0 of a repository of its own.
fn alone(case: &MergeCase) -> model::Merged {
    let mut counters = Counters::default();
    let mut base = Tree::default();
    let start = Case::new(0, case.subject, case.present);
    start.start(&mut base, &mut counters, &mut Vec::new());
    base.files.remove(&Case::filler(0));
    let side = |step: Step, names: Names<'_>, counters: &mut Counters| {
        let mut tree = base.clone();
        let mut state = start.clone();
        state.apply(
            step,
            names,
            &mut tree,
            counters,
            &mut Vec::new(),
            &mut Vec::new(),
            &Default::default(),
        );
        tree
    };
    let source = side(case.source, case.names("s"), &mut counters);
    let target = side(case.target, case.names("t"), &mut counters);
    model::merge(
        &base,
        &source,
        &target,
        |_| case.resolution,
        |file| counters.edited(file),
    )
}

/// The cases among `cases` the model merges with no conflict, their merges renumbering nothing,
/// each case that differs from the one before it only by its merge's renumbering left out.
pub fn conflict_free(cases: &[MergeCase]) -> Vec<MergeCase> {
    let mut kept: Vec<MergeCase> = Vec::new();
    for case in cases {
        let case = case.unrenumbered();
        if alone(&case).conflicts.is_empty() && kept.last() != Some(&case) {
            kept.push(case);
        }
    }
    kept
}

/// Runs `cases` on two branches in a repository named for `name`, the source branch adding
/// `padding` files beside them, and merges the source branch into the target branch with
/// `lore branch merge` ([`merge_branch`]).
pub async fn merge_into_target(
    name: &str,
    cases: &[MergeCase],
    padding: usize,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let mut sides = commit_sides(name, cases, (padding, 0), coverage, violations).await;
    merge_branch(&mut sides, SOURCE, cases, coverage, violations).await;
}

/// Runs `cases` on two branches in a repository named for `name`, the target branch adding
/// `padding` files beside them, and merges the target branch into the source branch with
/// `lore branch merge` ([`merge_branch`]).
pub async fn merge_into_source(
    name: &str,
    cases: &[MergeCase],
    padding: usize,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let mut sides = commit_sides(name, cases, (0, padding), coverage, violations).await;
    sides.line.switch(SOURCE).await;
    let main = sides.main.clone();
    merge_branch(&mut sides, &main, cases, coverage, violations).await;
}

/// Runs `cases`, which the model merges with no conflict, on two branches in a repository named
/// for `name`, the source branch adding `padding` files beside them, and merges the source
/// branch's latest revision onto the target branch's as the server's fast-forward merge does
/// ([`fast_forward`]), checking the merge, the history of every path it moved a file away from or
/// deleted a file at, and the history of every file of its cases. Its revision isn't committed
/// through the commit's test point, so it renumbers nothing.
pub async fn fast_forward_merge(
    name: &str,
    cases: &[MergeCase],
    padding: usize,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let mut sides = commit_sides(name, cases, (padding, 0), coverage, violations).await;
    let expected = expect_merge(&mut sides, SOURCE, cases);
    let line = &mut sides.line;
    let into = line.latest.expect("A branch revision");
    count_merged_branch_changes(line, (sides.base, expected.from), coverage).await;
    fast_forward(
        line,
        (sides.base, expected.from, into),
        (expected.merged.tree, expected.changes),
        violations,
    )
    .await;
    check_merged(line, violations).await;
}

/// The cases of a run committed on two branches from one merge base: the line, on the target
/// branch, the base's tree and recorded revision, and the target branch's name.
struct Sides {
    line: Line,
    base_tree: Tree,
    base: usize,
    main: String,
}

/// Commits the cases' starting files in a repository named for `name`, then each case's source
/// step on the source branch and its target step on the target branch, each branch adding the
/// count of files `padding` gives it beside them, source first ([`pad`]), and checks each branch's
/// revision. Answers the two branches with the instance on the target branch.
async fn commit_sides(
    name: &str,
    cases: &[MergeCase],
    padding: (usize, usize),
    coverage: &mut Coverage,
    violations: &mut Violations,
) -> Sides {
    let mut line = Line::create(name).await;
    let (base_tree, base_states) = line
        .start(
            &cases
                .iter()
                .map(|case| (case.subject, case.present))
                .collect::<Vec<_>>(),
            violations,
        )
        .await;
    let base = line.latest.expect("The setup is recorded");
    let main = line.branch.clone();

    line.create_branch(SOURCE).await;
    commit_side(
        &mut line,
        cases,
        &base_states,
        (&base_tree, "s", padding.0),
        |case| case.source,
        coverage,
        violations,
    )
    .await;
    line.switch(&main).await;
    commit_side(
        &mut line,
        cases,
        &base_states,
        (&base_tree, "t", padding.1),
        |case| case.target,
        coverage,
        violations,
    )
    .await;
    Sides {
        line,
        base_tree,
        base,
        main,
    }
}

/// Makes each case's step `step` picks on the branch the instance is on, from the merge base's
/// cases `base_states` and tree, and `padding` files beside them ([`pad`]), and commits them with
/// the line's tag `tag`.
async fn commit_side(
    line: &mut Line,
    cases: &[MergeCase],
    base_states: &[Case],
    (base_tree, tag, padding): (&Tree, &str, usize),
    step: impl Fn(&MergeCase) -> Step,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let mut states = base_states.to_vec();
    let mut tree = base_tree.clone();
    let mut ops = Vec::new();
    let mut renumberings = Vec::new();
    let mut asked: Vec<(usize, Step, Armed)> = Vec::new();
    for (case, state) in cases.iter().zip(states.iter_mut()) {
        let step = step(case);
        if let Some(armed) = state.apply(
            step,
            case.names(tag),
            &mut tree,
            &mut line.counters,
            &mut ops,
            &mut renumberings,
            &line.observed,
        ) {
            asked.push((state.id, step, armed));
        }
    }
    pad(padding, &mut tree, &mut line.counters, &mut ops);
    line.make(&ops).await;
    let renumberings = deletions_first(renumberings, &mut asked);
    let committed = line
        .commit(&format!("branch {tag}"), tree, renumberings, violations)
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

/// Adds `count` new files to `tree` and their writes to `ops`, outside every case's directory, in
/// directories of 500 files each: as a branch's changes from the merge base,
/// [`SOURCE_FILTER_THRESHOLD`] of them bring the count of its changes to that threshold or past
/// it.
fn pad(count: usize, tree: &mut Tree, counters: &mut Counters, ops: &mut Vec<Op>) {
    for index in 0..count {
        cases::add(
            tree,
            counters,
            ops,
            format!("{PADDING}/{}/{index}.txt", index / 500),
        );
    }
}

/// What the model expects of a merge of a branch into the line's: the merged branch's latest
/// recorded revision, the merge with every conflict resolved as its case says, what its delta may
/// record beyond a commit's, and the case each file belongs to.
struct ExpectedMerge {
    from: usize,
    merged: model::Merged,
    changes: MergeChanges,
    case_of: BTreeMap<Key, usize>,
}

/// What the model expects of a merge of branch `from` into the branch the line of `sides` is on,
/// from the cases' merge base, each conflict resolved as its case says.
fn expect_merge(sides: &mut Sides, from: &str, cases: &[MergeCase]) -> ExpectedMerge {
    let Sides {
        line, base_tree, ..
    } = sides;
    let (from_tree, from_latest) = line.branch_tip(from);
    let (from_tree, from_latest) = (from_tree.clone(), from_latest.expect("A branch revision"));
    let case_of = case_keys(cases, [base_tree, &from_tree, &line.tree]);
    let merged = model::merge(
        base_tree,
        &from_tree,
        &line.tree,
        |key| {
            case_of
                .get(&key)
                .map_or(Resolution::Mine, |&id| cases[id].resolution)
        },
        |file| line.counters.edited(file),
    );
    let tracked = tracked_by_merge(&line.tree, (base_tree, &from_tree), &merged.conflicts);
    let mut changed_keys: BTreeSet<Key> = model::diff(&line.tree, &merged.tree)
        .iter()
        .map(model::Change::key)
        .collect();
    changed_keys.extend(tracked.iter().copied());
    let touched_keys: BTreeSet<Key> = changed_keys.union(&merged.conflicts).copied().collect();
    let resolved_as = |wanted: Resolution| -> BTreeSet<Key> {
        merged
            .resolved
            .iter()
            .filter(|(_, resolution)| **resolution == wanted)
            .map(|(key, _)| *key)
            .collect()
    };
    let changes = MergeChanges {
        theirs: resolved_as(Resolution::Theirs),
        edited: resolved_as(Resolution::Edited),
        touched: touched_paths(
            [base_tree, &from_tree, &line.tree, &merged.tree],
            &touched_keys,
        ),
        moved_alike: checks::moved_alike(base_tree, &from_tree, &line.tree),
        brought_in: checks::brought_in(
            base_tree,
            [&from_tree, &line.tree],
            &merged.tree,
            &changed_keys,
        ),
        tracked,
    };
    ExpectedMerge {
        from: from_latest,
        merged,
        changes,
        case_of,
    }
}

/// Merges branch `from` into the branch the line of `sides` is on with `lore branch merge`,
/// counts the changes of branch `from` from the merge base against [`SOURCE_FILTER_THRESHOLD`]
/// ([`count_merged_branch_changes`]), resolves and commits it as each case says
/// ([`branch_merge`]), and checks the merge, the history of every path it moved a file away from
/// or deleted a file at and of every file of its cases, and for a merge that renumbered, of the
/// files a revision after it changes ([`after_merge`]).
async fn merge_branch(
    sides: &mut Sides,
    from: &str,
    cases: &[MergeCase],
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    let expected = expect_merge(sides, from, cases);
    let (base, base_tree) = (sides.base, &sides.base_tree);
    let line = &mut sides.line;
    count_merged_branch_changes(line, (base, expected.from), coverage).await;
    let from_tree = line.revisions.recorded[expected.from].tree.clone();
    let label = format!("merge into {}", line.branch);
    if !branch_merge(
        line,
        (&label, from, expected.from),
        (base_tree, &from_tree),
        (&expected.merged, expected.changes),
        (cases, &expected.case_of),
        coverage,
        violations,
    )
    .await
    {
        return;
    }
    check_merged(line, violations).await;
    after_merge(line, cases, violations).await;
}

/// Checks the history of every path the merge the line last recorded moved a file away from or
/// deleted a file at, and of every file of its cases it holds.
async fn check_merged(line: &Line, violations: &mut Violations) {
    line.check_vacated(violations).await;
    let last = line.latest.expect("The merge is recorded");
    let files: BTreeMap<String, Key> = line.revisions.recorded[last]
        .tree
        .files
        .iter()
        .filter(|(path, _)| Case::id_of(path).is_some())
        .map(|(path, file)| (path.clone(), file.key))
        .collect();
    check_histories_of(line, last, files, violations).await;
}

/// Counts the merge of recorded revision `from` into the line, from recorded revision `base`, by
/// the changes of `from` from `base` in the harness's own diff, moves paired, against
/// [`SOURCE_FILTER_THRESHOLD`], which the merge's 3-way diff compares with its count of those
/// changes: as [`MERGED_BRANCH_CHANGES_REACH_THRESHOLD`] or
/// [`MERGED_BRANCH_CHANGES_BELOW_THRESHOLD`]. Changes of a file's ID alone, which the merge's diff
/// leaves out where a merge kept them, may count or not; a merge they could put on either side
/// counts as [`MERGED_BRANCH_CHANGES_MAY_REACH_THRESHOLD`].
async fn count_merged_branch_changes(
    line: &Line,
    (base, from): (usize, usize),
    coverage: &mut Coverage,
) {
    let repository = line.instance.repository.clone();
    let signature = |index: usize| line.revisions.recorded[index].revision;
    let changes = diff_collect(
        repository.clone(),
        line.instance.state(signature(base)).await,
        repository,
        line.instance.state(signature(from)).await,
        None,
        FilterMode::View,
    )
    .await
    .expect("Failed to diff the merged branch against the merge base");
    let churn = changes
        .iter()
        .filter(|change| changes_file_id_alone(change))
        .count();
    let name = if changes.len() - churn >= SOURCE_FILTER_THRESHOLD {
        MERGED_BRANCH_CHANGES_REACH_THRESHOLD
    } else if changes.len() < SOURCE_FILTER_THRESHOLD {
        MERGED_BRANCH_CHANGES_BELOW_THRESHOLD
    } else {
        MERGED_BRANCH_CHANGES_MAY_REACH_THRESHOLD
    };
    coverage.count(name.to_string());
}

/// Whether `change` changes a file's ID and nothing else of it.
fn changes_file_id_alone(change: &NodeChange) -> bool {
    change.action != FileAction::Delete
        && change.from.address.context != change.to.address.context
        && !change.from.address.hash.is_zero()
        && change.from.address.hash == change.to.address.hash
}

/// The case each file of `trees` belongs to, by its path's case directory.
fn case_keys(cases: &[MergeCase], trees: [&Tree; 3]) -> BTreeMap<Key, usize> {
    let mut case_of = BTreeMap::new();
    for tree in trees {
        for (path, file) in &tree.files {
            if let Some(id) = Case::id_of(path).filter(|&id| id < cases.len()) {
                case_of.insert(file.key, id);
            }
        }
    }
    case_of
}

/// Merges branch `from`, whose latest recorded revision is `from_latest`, into the branch the
/// instance is on with `lore branch merge`, checks the conflicts it stages against the model's
/// `merged`, resolves each as its case says, checking after each resolve that the staged revision
/// holds one node per file ID, commits with the renumberings each case's merge step asks, but for
/// one of a node the staged revision holds neither at its path nor by the file ID of any of its
/// files, which is a shortfall, and checks the revision, whose delta may record what `changes`
/// allows, and the working tree. Every node of the staged revision counts, those flagged for
/// deletion included: a resolve leaves some of the nodes the commit keeps flagged that way. A
/// conflict resolved as edited is resolved at the one path the model keeps its file at, after the
/// working tree's file there is written with the content the model's edit gives it; its other
/// paths are left for that resolve to settle ([`resolve_left`]). Answers whether the merge was
/// committed.
async fn branch_merge(
    line: &mut Line,
    (label, from, from_latest): (&str, &str, usize),
    (base_tree, from_tree): (&Tree, &Tree),
    (merged, changes): (&model::Merged, MergeChanges),
    (cases, case_of): (&[MergeCase], &BTreeMap<Key, usize>),
    coverage: &mut Coverage,
    violations: &mut Violations,
) -> bool {
    if let Err(error) = line.instance.merge_staged(from).await {
        violations.push("merge", format!("{label}: the merge failed: {error:?}"));
        return false;
    }
    let staged = line
        .instance
        .staged()
        .await
        .expect("A merge leaves a staged revision");
    let staged_tree = line.instance.observe(staged).await;
    staged_tree.report_repeats(&format!("{label} staged"), violations);
    let conflicted: Vec<&String> = staged_tree
        .files()
        .filter(|(_, node)| node.record.is_staged_merge_conflict())
        .map(|(path, _)| path)
        .collect();
    let mut found: BTreeSet<Key> = BTreeSet::new();
    let (mut mine, mut theirs, mut edited) = (Vec::new(), Vec::new(), Vec::new());
    for path in conflicted {
        let keys: Vec<Key> = [&line.tree, from_tree, base_tree]
            .iter()
            .filter_map(|tree| tree.files.get(path).map(|file| file.key))
            .collect();
        if keys.is_empty() {
            violations.push(
                "merge-conflicts",
                format!("{label}: conflict at {path}, which the model holds no file at"),
            );
            continue;
        }
        found.extend(keys.iter().copied());
        let resolution = keys
            .iter()
            .find_map(|key| merged.resolved.get(key))
            .copied()
            .or_else(|| {
                keys.first()
                    .and_then(|key| case_of.get(key))
                    .map(|&id| cases[id].resolution)
            })
            .unwrap_or(Resolution::Mine);
        match resolution {
            Resolution::Mine => mine.push(path.clone()),
            Resolution::Theirs => theirs.push(path.clone()),
            Resolution::Edited => {
                if let Some(file) = keys
                    .iter()
                    .find_map(|key| merged.edited.get(key))
                    .filter(|file| merged.tree.files.get(path) == Some(*file))
                {
                    edited.push((path.clone(), *file));
                }
            }
        }
    }
    for key in merged.conflicts.difference(&found) {
        let path = [&line.tree, from_tree, base_tree]
            .iter()
            .find_map(|tree| tree.path_of(*key))
            .unwrap_or("?")
            .to_string();
        violations.push(
            "merge-conflicts",
            format!("{label}: {path} is not in conflict"),
        );
    }
    for key in found.difference(&merged.conflicts) {
        let path = [&line.tree, from_tree, base_tree]
            .iter()
            .find_map(|tree| tree.path_of(*key))
            .unwrap_or("?")
            .to_string();
        violations.push("merge-conflicts", format!("{label}: {path} is in conflict"));
    }
    if !mine.is_empty() {
        line.instance.resolve_mine(&mine).await;
        check_one_file_per_file_id(line, &format!("{label} resolved as mine"), violations).await;
    }
    if !theirs.is_empty() {
        line.instance.resolve_theirs(&theirs).await;
        check_one_file_per_file_id(line, &format!("{label} resolved as theirs"), violations).await;
    }
    if !edited.is_empty() {
        for (path, file) in &edited {
            line.instance.write(path, &model::content(*file));
        }
        let paths: Vec<String> = edited.into_iter().map(|(path, _)| path).collect();
        line.instance.resolve(&paths).await;
        check_one_file_per_file_id(line, &format!("{label} resolved as edited"), violations).await;
    }
    resolve_left(line, label, violations).await;

    let staged = line
        .instance
        .staged()
        .await
        .expect("A merge leaves a staged revision");
    let staged_tree = line.instance.observe(staged).await;
    let staged_file_ids: BTreeSet<Context> = staged_tree
        .files()
        .map(|(_, node)| node.file_id())
        .collect();
    let holds = |path: &str| {
        let keys: Vec<Key> = match merged.tree.files.get(path) {
            Some(file) => vec![file.key],
            None => merged.tree.below(path).map(|(_, file)| file.key).collect(),
        };
        staged_tree.nodes.contains_key(path)
            || keys.iter().any(|key| {
                line.bindings
                    .file_ids
                    .get(key)
                    .is_none_or(|file_id| staged_file_ids.contains(file_id))
            })
    };
    let mut renumberings = Vec::new();
    let mut asked: Vec<(usize, Step, Armed)> = Vec::new();
    for (id, case) in cases.iter().enumerate() {
        let mut state = Case::new(id, case.subject, true);
        let Some(path) = state.subject_in(&merged.tree) else {
            continue;
        };
        state.path = path;
        let before = renumberings.len();
        let Some(armed) = state.arm(case.merge, Vec::new(), &mut renumberings) else {
            continue;
        };
        if let Some(absent) = renumberings[before..]
            .iter()
            .find(|renumbering| !holds(&renumbering.path))
        {
            coverage.fall_short(
                format!("{MERGE_PREFIX}skipped absent"),
                Shortfall {
                    detail: format!(
                        "{}: {MERGE_PREFIX}{}: the renumbering of {} was left out, as the merge \
                         holds neither it nor its files",
                        Case::root(id),
                        case.merge.label(),
                        absent.path
                    ),
                    no_free_slot: false,
                },
                violations,
            );
            renumberings.truncate(before);
            continue;
        }
        asked.push((id, case.merge, armed));
    }
    let Some(committed) = line
        .commit_merge(
            label,
            (merged.tree.clone(), changes),
            renumberings,
            from_latest,
            violations,
        )
        .await
    else {
        return false;
    };
    record_renumberings(
        &asked,
        (&committed, &line.observed),
        MERGE_PREFIX,
        coverage,
        violations,
    );

    let working: BTreeMap<String, String> = line.instance.working_tree();
    let expected: BTreeMap<String, String> = merged
        .tree
        .files
        .iter()
        .map(|(path, file)| (path.clone(), model::content(*file)))
        .collect();
    for (path, content) in &expected {
        match working.get(path) {
            Some(held) if held == content => {}
            Some(_) => violations.push(
                "working-tree",
                format!("{label}: {path} holds other content"),
            ),
            None => violations.push("working-tree", format!("{label}: {path} is missing")),
        }
    }
    for path in working.keys().filter(|path| !expected.contains_key(*path)) {
        violations.push(
            "working-tree",
            format!("{label}: {path} is not in the model"),
        );
    }
    true
}

/// Edits every file of each case whose merge renumbered a node in a revision after the merge, and
/// checks the history of each from it, which reads the merge's renumbered nodes through the
/// history pointers of the revision after it.
async fn after_merge(line: &mut Line, cases: &[MergeCase], violations: &mut Violations) {
    let mut tree = line.tree.clone();
    let mut ops = Vec::new();
    let mut edited: BTreeMap<String, Key> = BTreeMap::new();
    for (id, _) in cases
        .iter()
        .enumerate()
        .filter(|(_, case)| case.merge.renumbers() || case.merge.reuse)
    {
        let files: Vec<(String, File)> = line
            .tree
            .below(&Case::root(id))
            .map(|(path, file)| (path.clone(), *file))
            .collect();
        for (path, file) in files {
            let file = line.counters.edited(file);
            ops.push(Op::Write(path.clone(), model::content(file)));
            tree.files.insert(path.clone(), file);
            edited.insert(path, file.key);
        }
    }
    if ops.is_empty() {
        return;
    }
    line.make(&ops).await;
    line.commit("after merge", tree, Vec::new(), violations)
        .await;
    let last = line
        .latest
        .expect("The revision after the merge is recorded");
    check_histories_of(line, last, edited, violations).await;
}

/// Reports each conflict the resolves left unresolved, a conflict at a path the model resolves
/// elsewhere among them, and resolves it as the working tree holds it, so the merge commits.
async fn resolve_left(line: &Line, label: &str, violations: &mut Violations) {
    let staged = line
        .instance
        .staged()
        .await
        .expect("A merge leaves a staged revision");
    let staged_tree = line.instance.observe(staged).await;
    let left: Vec<String> = staged_tree
        .files()
        .filter(|(_, node)| node.record.is_staged_merge_unresolved())
        .map(|(path, _)| path.clone())
        .collect();
    for path in &left {
        violations.push(
            "merge",
            format!("{label}: {path} is in conflict after its resolve"),
        );
    }
    line.instance.resolve(&left).await;
}

/// Checks that the staged revision a resolve left keeps one node per file ID among the files it
/// holds out of conflict, as every revision does. A conflict not resolved yet may stand at each
/// path a side holds its file at.
async fn check_one_file_per_file_id(line: &Line, label: &str, violations: &mut Violations) {
    let Some(staged) = line.instance.staged().await else {
        return;
    };
    let staged_tree = line.instance.observe(staged).await;
    staged_tree.report_repeats(&format!("{label} staged"), violations);
    let mut paths_of: BTreeMap<Context, Vec<&str>> = BTreeMap::new();
    for (path, node) in staged_tree.files() {
        if !node.record.is_staged_delete()
            && !node.record.is_staged_merge_unresolved()
            && !node.file_id().is_zero()
        {
            paths_of.entry(node.file_id()).or_default().push(path);
        }
    }
    for paths in paths_of.values().filter(|paths| paths.len() > 1) {
        violations.push(
            "file-id",
            format!(
                "{label}: the resolve left one file ID on {}",
                paths.join(", ")
            ),
        );
    }
}

/// Merges recorded revision `source` onto recorded revision `target` from recorded revision
/// `base`, as the server's fast-forward merge does, and checks the revision against the model's
/// merged `tree`, whose delta may record what `changes` allows.
async fn fast_forward(
    line: &mut Line,
    (base, source, target): (usize, usize, usize),
    (tree, changes): (Tree, MergeChanges),
    violations: &mut Violations,
) {
    let repository = line.instance.repository.clone();
    let signature = |index: usize| line.revisions.recorded[index].revision;
    let mut diff = match diff3_collect_stacked_in_debug(
        repository.clone(),
        signature(base),
        signature(source),
        signature(target),
        None,
        true,
    )
    .await
    {
        Ok(diff) => diff,
        Err(error) => {
            violations.push("merge", format!("fast-forward: the diff failed: {error:?}"));
            return;
        }
    };
    if !diff.conflicts.is_empty() {
        for conflict in &diff.conflicts {
            violations.push(
                "merge-conflicts",
                format!("fast-forward: {} is in conflict", conflict.1.path()),
            );
        }
        return;
    }
    let merged: Arc<State> = line.instance.state(signature(target)).await;
    let source_state = line.instance.state(signature(source)).await;
    if let Err(error) = merge_tree_changes_stacked_in_debug(
        repository.clone(),
        merged.clone(),
        &source_state,
        &mut diff.changes,
    )
    .await
    {
        violations.push(
            "merge",
            format!("fast-forward: the merge failed: {error:?}"),
        );
        return;
    }
    let revision = merged
        .serialize_stacked_in_debug(repository, &line.instance.write_token)
        .await
        .expect("Failed to store the merged revision");
    line.record_merge(
        "fast-forward",
        revision,
        (tree, changes),
        source,
        violations,
    )
    .await;
}

/// Every path a file of `keys` holds in one of `trees`.
fn touched_paths(trees: [&Tree; 4], keys: &BTreeSet<Key>) -> BTreeSet<String> {
    trees
        .iter()
        .flat_map(|tree| tree.files.iter())
        .filter(|(_, file)| keys.contains(&file.key))
        .map(|(path, _)| path.clone())
        .collect()
}

/// The files a merge of the merged branch's tree `from_tree` into the branch whose tree is
/// `into_tree`, from their base `base_tree`, may record as changed though their state is the first
/// parent's (`MergeChanges::tracked`): those of `conflicts` it resolves to that state, and those
/// both branches changed alike ([`changed_alike`]).
fn tracked_by_merge(
    into_tree: &Tree,
    (base_tree, from_tree): (&Tree, &Tree),
    conflicts: &BTreeSet<Key>,
) -> BTreeSet<Key> {
    conflicts
        .union(&changed_alike(base_tree, from_tree, into_tree))
        .copied()
        .collect()
}

/// The files both branches changed alike from their base `base`: `source` and `target` each hold
/// the file, both at one path the base holds it elsewhere, or both with one content the base's
/// differs from. A merge records such a file as changed, though its state may be the first
/// parent's.
fn changed_alike(base: &Tree, source: &Tree, target: &Tree) -> BTreeSet<Key> {
    let held = |tree: &Tree| -> HashMap<Key, (String, u32)> {
        tree.files
            .iter()
            .map(|(path, file)| (file.key, (path.clone(), file.version)))
            .collect()
    };
    let (base, target) = (held(base), held(target));
    source
        .files
        .iter()
        .filter(|(path, file)| {
            let (Some((base_path, base_version)), Some((target_path, target_version))) =
                (base.get(&file.key), target.get(&file.key))
            else {
                return false;
            };
            (*path == target_path && *path != base_path)
                || (file.version == *target_version && file.version != *base_version)
        })
        .map(|(_, file)| file.key)
        .collect()
}
