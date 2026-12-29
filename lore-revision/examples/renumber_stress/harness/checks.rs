// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The checks of what Lore stored and answered against the model: the committed tree, the delta,
//! the history pointers, the diffs, the merges and the file history.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use super::cases::Case;
use super::model::Change;
use super::model::Key;
use super::model::Tree;
use super::model::content;
use super::observe::Observed;
use super::observe::Stored;

/// The findings of a run, each printed to stderr as it is found, as
/// `VIOLATION <class>: <detail> [<case>] (<run>)`, its case the label of the case a path in the
/// detail is below; a self-check's kept by class instead ([`Violations::kept`]).
#[derive(Debug)]
pub struct Violations {
    run: String,
    cases: Vec<String>,
    count: usize,
    /// The class of each finding, and `shortfall` for each shortfall, kept in place of printing
    /// them by a self-check.
    kept: Option<Vec<&'static str>>,
}

impl Violations {
    /// The findings of the run `run`, whose cases have the labels `cases` by ID.
    pub fn new(run: String, cases: Vec<String>) -> Violations {
        Violations {
            run,
            cases,
            count: 0,
            kept: None,
        }
    }

    /// The findings of a self-check's case, kept by class rather than printed.
    pub fn kept() -> Violations {
        Violations {
            kept: Some(Vec::new()),
            ..Violations::new("self-check".to_string(), Vec::new())
        }
    }

    /// Records a finding of `class` and prints it, or keeps its class for a self-check.
    pub fn push(&mut self, class: &'static str, detail: String) {
        self.count += 1;
        match &mut self.kept {
            Some(kept) => kept.push(class),
            None => eprintln!(
                "VIOLATION {class}: {detail} [{}] ({})",
                self.case_of(&detail),
                self.run
            ),
        }
    }

    /// Prints a shortfall of coverage that isn't a finding, as
    /// `SHORTFALL <detail> [<case>] (<run>)`, or keeps it as `shortfall` for a self-check.
    pub fn note_shortfall(&mut self, detail: &str) {
        match &mut self.kept {
            Some(kept) => kept.push("shortfall"),
            None => println!(
                "SHORTFALL {detail} [{}] ({})",
                self.case_of(detail),
                self.run
            ),
        }
    }

    /// The class of each finding a self-check kept, and `shortfall` for each shortfall, in the
    /// order found.
    pub fn classes(&self) -> &[&'static str] {
        self.kept.as_deref().unwrap_or_default()
    }

    /// The label of the case the first path of `detail` below a case's directory names.
    fn case_of(&self, detail: &str) -> &str {
        detail
            .split([' ', ':', '/', ','])
            .find_map(Case::id_of)
            .and_then(|id| self.cases.get(id))
            .map_or("", String::as_str)
    }

    /// How many findings it recorded.
    pub fn count(&self) -> usize {
        self.count
    }
}

/// What the model's identities are in Lore: the file ID each file took when it was added, bound
/// when first seen and checked from then on, and the first file bound to each file ID, so the tree
/// check can report a file that holds a file ID another file of the run took, in its revision or an
/// earlier one.
#[derive(Debug, Default)]
pub struct Bindings {
    pub file_ids: HashMap<Key, Context>,
    files: HashMap<Context, Key>,
}

/// Checks the stored tree `observed` against the model's `tree`: the same files at the same paths,
/// each with its bound file ID, one no other file of the run took, and with the address hash of
/// the content the model gives its version ([`content`]), the BLAKE3 hash of that content as it is
/// stored as one fragment, and the same directories.
pub fn tree(
    label: &str,
    tree: &Tree,
    observed: &Observed,
    bindings: &mut Bindings,
    violations: &mut Violations,
) {
    let stored: BTreeSet<&String> = observed.files().map(|(path, _)| path).collect();
    let expected: BTreeSet<&String> = tree.files.keys().collect();
    for path in expected.difference(&stored) {
        violations.push("tree", format!("{label}: {path} is missing"));
    }
    for path in stored.difference(&expected) {
        violations.push("tree", format!("{label}: {path} is not in the model"));
    }
    for (path, file) in &tree.files {
        let Some(node) = observed.nodes.get(path).filter(|node| !node.directory()) else {
            continue;
        };
        match bindings.file_ids.get(&file.key) {
            Some(file_id) if *file_id != node.file_id() => violations.push(
                "file-id",
                format!(
                    "{label}: {path} holds file ID {} where the file took {file_id}",
                    node.file_id()
                ),
            ),
            Some(_) => {}
            None => {
                bindings.file_ids.insert(file.key, node.file_id());
                let owner = *bindings.files.entry(node.file_id()).or_insert(file.key);
                if owner != file.key {
                    violations.push(
                        "file-id",
                        format!(
                            "{label}: {path} holds file ID {}, which the file at {} took first",
                            node.file_id(),
                            tree.path_of(owner)
                                .unwrap_or("a path the model no longer holds")
                        ),
                    );
                }
            }
        }
        if node.hash() != Hash::hash_buffer(content(*file).as_bytes()) {
            violations.push(
                "content",
                format!(
                    "{label}: {path} holds content other than version {}",
                    file.version
                ),
            );
        }
    }
    let directories: BTreeSet<String> = observed.directories().cloned().collect();
    let expected = tree.directories();
    for path in expected.difference(&directories) {
        violations.push("tree", format!("{label}: directory {path} is missing"));
    }
    for path in directories.difference(&expected) {
        violations.push(
            "tree",
            format!("{label}: directory {path} is not in the model"),
        );
    }
    let mut seen: HashMap<Context, &String> = HashMap::new();
    for (path, node) in observed.files() {
        if let Some(other) = seen.insert(node.file_id(), path) {
            violations.push(
                "file-id",
                format!("{label}: {path} and {other} hold one file ID"),
            );
        }
    }
}

/// The directory changes from one tree to another: each directory moved whole, by its old and new
/// path, and the directories added and deleted other than at or below a move's ends.
#[derive(Debug, Default)]
pub struct DirectoryChanges {
    pub moved: Vec<(String, String)>,
    pub added: BTreeSet<String>,
    pub deleted: BTreeSet<String>,
}

/// The directory changes the model makes from `from` to `to`.
pub fn directory_changes(from: &Tree, to: &Tree) -> DirectoryChanges {
    let moved = moved_directories(from, to);
    let (before, after) = (from.directories(), to.directories());
    let added = after
        .difference(&before)
        .filter(|path| !moved.iter().any(|(_, new)| at_or_below(path, new)))
        .cloned()
        .collect();
    let deleted = before
        .difference(&after)
        .filter(|path| !moved.iter().any(|(old, _)| at_or_below(path, old)))
        .cloned()
        .collect();
    DirectoryChanges {
        moved,
        added,
        deleted,
    }
}

/// Whether `path` is `directory` or below it.
fn at_or_below(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What a merge's delta records beyond a commit's: the files it may record as changed though
/// their state is the first parent's, those whose conflict it resolved to that state and those
/// both branches changed alike; the files whose conflict it resolved to the merged branch's side;
/// the files whose conflict it resolved as edited at the path it staged it at; every path a file
/// it changed, tracked or resolved holds in the merge base, either branch or the merge; the
/// directories both branches moved alike, by their old and new paths; and the directories it
/// brings in, which the base lacks: those a change it makes puts a file below, and those at or
/// below a directory a branch moved in ([`brought_in`]).
#[derive(Debug, Default)]
pub struct MergeChanges {
    pub tracked: BTreeSet<Key>,
    pub theirs: BTreeSet<Key>,
    pub edited: BTreeSet<Key>,
    pub touched: BTreeSet<String>,
    pub moved_alike: Vec<(String, String)>,
    pub brought_in: BTreeSet<String>,
}

/// The directories a merge to `merged` from the merge base `base`, of the branches whose trees
/// are `branches`, brings in: those of `merged` the base lacks that a file of `changed`, the files
/// the merge changes or records as changed, stands below in `merged`, and those at or below a
/// directory a branch moved from the base.
pub fn brought_in(
    base: &Tree,
    branches: [&Tree; 2],
    merged: &Tree,
    changed: &BTreeSet<Key>,
) -> BTreeSet<String> {
    let held = base.directories();
    let paths: Vec<&str> = merged
        .files
        .iter()
        .filter(|(_, file)| changed.contains(&file.key))
        .map(|(path, _)| path.as_str())
        .collect();
    let moved_in: Vec<String> = branches
        .iter()
        .flat_map(|branch| moved_directories(base, branch))
        .map(|(_, new)| new)
        .collect();
    merged
        .directories()
        .into_iter()
        .filter(|directory| !held.contains(directory))
        .filter(|directory| {
            paths.iter().any(|path| at_or_below(path, directory))
                || moved_in.iter().any(|moved| at_or_below(directory, moved))
        })
        .collect()
}

/// An entry of a delta as the checks compare it: the node, the action, and whether it is flagged
/// as modified.
type Entry = (NodeID, u16, bool);

/// The entries a delta must and may hold.
#[derive(Debug, Default)]
struct Expected {
    /// Entries it must hold.
    required: BTreeSet<Entry>,
    /// Entries it must hold, flagged as modified or not: a node and an action.
    either: BTreeSet<(NodeID, u16)>,
    /// Entries it may hold.
    optional: BTreeSet<Entry>,
}

impl Expected {
    /// Requires the entry of the node at `path` in `side`, where it holds one.
    fn require(&mut self, side: &Observed, path: &str, action: FileAction, modified: bool) {
        if let Some(node) = side.nodes.get(path) {
            self.required.insert((node.id, action as u16, modified));
        }
    }

    /// Requires the entry of the node at `path` in `side`, flagged as modified or not.
    fn require_either(&mut self, side: &Observed, path: &str, action: FileAction) {
        if let Some(node) = side.nodes.get(path) {
            self.either.insert((node.id, action as u16));
        }
    }

    /// Allows the entry of the node at `path` in `side` with `action`, flagged as modified or not.
    fn allow(&mut self, side: &Observed, path: &str, action: FileAction) {
        if let Some(node) = side.nodes.get(path) {
            for modified in [false, true] {
                self.optional.insert((node.id, action as u16, modified));
            }
        }
    }

    /// Whether a recorded entry is one the delta must or may hold.
    fn admits(&self, entry: &Entry) -> bool {
        self.required.contains(entry)
            || self.either.contains(&(entry.0, entry.1))
            || self.optional.contains(entry)
    }

    /// Requires what a commit and a merge both record of the deletions among the model's
    /// `changes` and its directory changes `directories`: each deleted file and directory as
    /// deleted under its ID in the first parent, `parent_observed`.
    fn require_deletions(
        &mut self,
        parent_observed: &Observed,
        changes: &[Change],
        directories: &DirectoryChanges,
    ) {
        for change in changes {
            if let Change::Delete { path, .. } = change {
                self.require(parent_observed, path, FileAction::Delete, false);
            }
        }
        for path in &directories.deleted {
            self.require(parent_observed, path, FileAction::Delete, false);
        }
    }
}

/// Every path a change of `changes` stands at, a move's both ends.
fn changed_paths(changes: &[Change]) -> Vec<&str> {
    let mut paths = Vec::with_capacity(changes.len());
    for change in changes {
        match change {
            Change::Add { path, .. }
            | Change::Delete { path, .. }
            | Change::Modify { path, .. } => paths.push(path.as_str()),
            Change::Move { from, to, .. } => {
                paths.push(from.as_str());
                paths.push(to.as_str());
            }
        }
    }
    paths
}

/// Checks `delta`, the delta of a commit whose stored tree is `observed`, against the model's
/// changes from its first parent's tree `parent` to its tree `tree`. Each added, modified and
/// moved file is recorded under its ID in the revision and each deleted one under its ID in the
/// first parent, `parent_observed`: an add, a modification flagged as modified, a move, and a
/// deletion. A file a directory's move carries is recorded as moved too, as staging the
/// directory's move stages each file below it as moved. A move is recorded unflagged though the
/// file's content changed where the move was staged before the edit, as a staged move carries the
/// edit, and flagged as modified where the move was marked dirty and not staged, its destination
/// among `dirty_moved` (`State::staged_edit_flags`). Each moved, added and deleted directory is
/// recorded as moved, added or deleted, and a directory the first parent holds above a change may
/// be recorded as kept. No node is recorded twice on one side ([`check_entries`]).
pub fn commit_delta(
    label: &str,
    (parent, parent_observed): (&Tree, &Observed),
    (tree, observed): (&Tree, &Observed),
    dirty_moved: &BTreeSet<String>,
    delta: &[NodeDelta],
    violations: &mut Violations,
) {
    let mut expected = Expected::default();
    let directories = directory_changes(parent, tree);
    let changes = super::model::diff(parent, tree);
    for change in &changes {
        match change {
            Change::Add { path, .. } => expected.require(observed, path, FileAction::Add, false),
            Change::Modify { path, .. } => {
                expected.require(observed, path, FileAction::Keep, true);
            }
            Change::Move { to, modified, .. } => {
                expected.require(
                    observed,
                    to,
                    FileAction::Move,
                    *modified && dirty_moved.contains(to),
                );
            }
            Change::Delete { .. } => {}
        }
    }
    expected.require_deletions(parent_observed, &changes, &directories);
    for (_, new) in &directories.moved {
        expected.require(observed, new, FileAction::Move, false);
    }
    for path in &directories.added {
        expected.require(observed, path, FileAction::Add, false);
    }
    let held = parent.directories();
    for directory in ancestors(&changed_paths(&changes)) {
        if held.contains(&directory) {
            expected.optional.extend(
                observed
                    .nodes
                    .get(&directory)
                    .map(|node| (node.id, FileAction::Keep as u16, false)),
            );
        }
    }
    check_entries(
        label,
        &expected,
        delta,
        (parent_observed, observed),
        violations,
    );
}

/// Checks `delta`, the delta of a merge whose stored tree is `observed`, against the model's
/// changes from its first parent's tree `parent` to its tree `tree`, as [`commit_delta`] does a
/// commit's, but for what a merge records otherwise, and answers the files of
/// `MergeChanges::tracked` it records. A merge, where `merge` gives what it records beyond a
/// commit, flags a modification as modified only where it resolved the file's conflict to the
/// merged branch's side, and records a move unflagged except where it resolved the file's conflict
/// to that side: that resolve moves the first parent's node of the file to the merged branch's path
/// and stages the merged branch's content on it, so the move is flagged as modified where that
/// content differs from the first parent's. It records a file whose conflict it resolved as edited
/// flagged as modified or not. It records a directory it moves as deleted at its old path and added
/// at its new one, and each directory it adds as added, flagged as modified or not. It may record a
/// directory it brings in (`MergeChanges::brought_in`) that the first parent lacks as added,
/// flagged as modified or not, a directory both branches moved alike as kept, flagged as modified
/// or not, a directory the first parent holds above a path it touched as kept and unflagged, as a
/// commit does, and a file of `MergeChanges::tracked` whose state is the first parent's as kept,
/// flagged as modified or not, never as moved, as it stays at the first parent's path.
pub fn merge_delta(
    label: &str,
    (parent, parent_observed): (&Tree, &Observed),
    (tree, observed): (&Tree, &Observed),
    merge: &MergeChanges,
    delta: &[NodeDelta],
    violations: &mut Violations,
) -> BTreeSet<Key> {
    let mut expected = Expected::default();
    let directories = directory_changes(parent, tree);
    let changes = super::model::diff(parent, tree);
    for change in &changes {
        match change {
            Change::Add { path, key } if merge.edited.contains(key) => {
                expected.require_either(observed, path, FileAction::Add);
            }
            Change::Modify { path, key } if merge.edited.contains(key) => {
                expected.require_either(observed, path, FileAction::Keep);
            }
            Change::Move { to, key, .. } if merge.edited.contains(key) => {
                expected.require_either(observed, to, FileAction::Move);
            }
            Change::Add { path, .. } => expected.require(observed, path, FileAction::Add, false),
            Change::Modify { path, key } => {
                expected.require(observed, path, FileAction::Keep, merge.theirs.contains(key));
            }
            Change::Move {
                to, key, modified, ..
            } => {
                let flagged = *modified && merge.theirs.contains(key);
                expected.require(observed, to, FileAction::Move, flagged);
            }
            Change::Delete { .. } => {}
        }
    }
    expected.require_deletions(parent_observed, &changes, &directories);
    for (old, new) in &directories.moved {
        expected.require(parent_observed, old, FileAction::Delete, false);
        expected.require_either(observed, new, FileAction::Add);
    }
    for path in &directories.added {
        expected.require_either(observed, path, FileAction::Add);
    }
    let held = parent.directories();
    let changed: BTreeSet<Key> = changes.iter().map(Change::key).collect();
    let mut tracked: HashMap<NodeID, Key> = HashMap::new();
    for (path, file) in &tree.files {
        if merge.tracked.contains(&file.key)
            && !changed.contains(&file.key)
            && let Some(node) = observed.nodes.get(path)
        {
            tracked.insert(node.id, file.key);
            expected.allow(observed, path, FileAction::Keep);
        }
    }
    for directory in merge
        .brought_in
        .iter()
        .filter(|directory| !held.contains(*directory))
    {
        expected.allow(observed, directory, FileAction::Add);
    }
    let touched: Vec<&str> = merge.touched.iter().map(String::as_str).collect();
    for directory in ancestors(&touched) {
        if held.contains(&directory) {
            expected.optional.extend(
                observed
                    .nodes
                    .get(&directory)
                    .map(|node| (node.id, FileAction::Keep as u16, false)),
            );
        }
    }
    for (_, new) in &merge.moved_alike {
        expected.allow(observed, new, FileAction::Keep);
    }
    let recorded = check_entries(
        label,
        &expected,
        delta,
        (parent_observed, observed),
        violations,
    );
    recorded
        .iter()
        .filter(|entry| entry.1 != FileAction::Delete as u16)
        .filter_map(|entry| tracked.get(&entry.0).copied())
        .collect()
}

/// Checks the entries of `delta` against `expected`, and answers them as the checks compare
/// them. Each entry names a node of the revision, `observed`, or for a deletion one of the first
/// parent, `parent_observed`; no node is named twice on one side; each required entry is there;
/// and every entry is one `expected` admits.
fn check_entries(
    label: &str,
    expected: &Expected,
    delta: &[NodeDelta],
    (parent_observed, observed): (&Observed, &Observed),
    violations: &mut Violations,
) -> BTreeSet<Entry> {
    let mut recorded: BTreeSet<Entry> = BTreeSet::new();
    let mut named: BTreeSet<(NodeID, bool)> = BTreeSet::new();
    for entry in delta {
        let deletion = entry.action == FileAction::Delete as u16;
        let side = if deletion { parent_observed } else { observed };
        if !side.paths.contains_key(&entry.node) {
            violations.push(
                "delta",
                format!(
                    "{label}: entry {} {} names no node of the {}",
                    entry.node,
                    action_name(entry.action),
                    if deletion { "first parent" } else { "revision" }
                ),
            );
            continue;
        }
        let compared = (
            entry.node,
            entry.action,
            entry.flags & change::Flags::Modify.bits() != 0,
        );
        if !named.insert((entry.node, deletion)) {
            violations.push(
                "delta",
                format!(
                    "{label}: {} recorded beside another entry of its node",
                    describe(compared, observed, parent_observed)
                ),
            );
        }
        recorded.insert(compared);
    }
    let missing = expected
        .required
        .iter()
        .copied()
        .filter(|entry| !recorded.contains(entry))
        .chain(
            expected
                .either
                .iter()
                .filter(|(node, action)| {
                    !recorded.contains(&(*node, *action, false))
                        && !recorded.contains(&(*node, *action, true))
                })
                .map(|&(node, action)| (node, action, false)),
        );
    for entry in missing {
        violations.push(
            "delta",
            format!(
                "{label}: missing {}",
                describe(entry, observed, parent_observed)
            ),
        );
    }
    for entry in recorded.iter().filter(|entry| !expected.admits(entry)) {
        violations.push(
            "delta",
            format!(
                "{label}: unexpected {}",
                describe(*entry, observed, parent_observed)
            ),
        );
    }
    recorded
}

/// Every directory above one of `paths`, the root left out.
fn ancestors(paths: &[&str]) -> BTreeSet<String> {
    let mut directories = BTreeSet::new();
    for path in paths {
        let mut at = *path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            if !directories.insert(parent.to_string()) {
                break;
            }
            at = parent;
        }
    }
    directories
}

/// Each directory of `parent` the model's `tree` holds the files of under another path, by its old
/// path and its new one: the directories a move of a directory took.
fn moved_directories(parent: &Tree, tree: &Tree) -> Vec<(String, String)> {
    let paths = tree.paths();
    let mut moved = Vec::new();
    for directory in parent.directories() {
        let mut destination: Option<String> = None;
        let mut whole = true;
        for (path, file) in parent.below(&directory) {
            let Some(now) = paths.get(&file.key) else {
                whole = false;
                break;
            };
            let rest = &path[directory.len()..];
            let Some(base) = now.strip_suffix(rest) else {
                whole = false;
                break;
            };
            match &destination {
                Some(seen) if seen != base => {
                    whole = false;
                    break;
                }
                Some(_) => {}
                None => destination = Some(base.to_string()),
            }
        }
        if whole
            && let Some(destination) = destination
            && destination != directory
        {
            moved.push((directory, destination));
        }
    }
    moved
}

/// The directories both `source` and `target` moved whole from `base` to one path, by their old
/// and new paths.
pub fn moved_alike(base: &Tree, source: &Tree, target: &Tree) -> Vec<(String, String)> {
    let by_source = moved_directories(base, source);
    moved_directories(base, target)
        .into_iter()
        .filter(|moved| by_source.contains(moved))
        .collect()
}

/// Whether the move of a file from `from` to `to` is that of a directory above it.
fn moved_with_directory(from: &str, to: &str, moved: &[(String, String)]) -> bool {
    moved.iter().any(|(old, new)| {
        from.strip_prefix(old.as_str())
            .zip(to.strip_prefix(new.as_str()))
            .is_some_and(|(a, b)| a == b && a.starts_with('/'))
    })
}

/// A delta entry, spelled for a finding with the path it names, in the revision or for a deletion
/// in its first parent.
fn describe(
    (node, action, modified): Entry,
    observed: &Observed,
    parent_observed: &Observed,
) -> String {
    let side = if action == FileAction::Delete as u16 {
        parent_observed
    } else {
        observed
    };
    let path = side.paths.get(&node);
    let kind = match path.map(|path| side.nodes[path].directory()) {
        Some(true) => "directory ",
        _ => "",
    };
    format!(
        "{}{} of {kind}{} (node {node})",
        action_name(action),
        if modified { " (modified)" } else { "" },
        path.map_or("?", String::as_str)
    )
}

/// The name of a stored action.
pub fn action_name(action: u16) -> &'static str {
    match action {
        action if action == FileAction::Keep as u16 => "keep",
        action if action == FileAction::Add as u16 => "add",
        action if action == FileAction::Delete as u16 => "delete",
        action if action == FileAction::Copy as u16 => "copy",
        action if action == FileAction::Move as u16 => "move",
        _ => "unknown",
    }
}

/// The stored trees of the revisions a weave check reads, by signature, each read once.
#[derive(Default)]
pub struct StoredTrees {
    trees: HashMap<Hash, Observed>,
}

impl StoredTrees {
    /// What `revision` stores, or why it can't be read.
    pub async fn get(
        &mut self,
        repository: &Arc<RepositoryContext>,
        revision: Hash,
    ) -> Result<&Observed, String> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.trees.entry(revision) {
            let state = State::deserialize(repository.clone(), revision)
                .await
                .map_err(|error| format!("{error:?}"))?;
            entry.insert(super::observe::observe(repository, &state).await);
        }
        Ok(&self.trees[&revision])
    }
}

/// The files of a revision whose history pointers the weave check reads apart: those the revision
/// added, which point to no revision on either line, but for the files a merge added from its
/// second parent, which point to none on the first-parent line and whose second-parent pointer the
/// weave sets. A file at a path of `by_path`, where a merge's second parent holds another file, may
/// point on the second-parent line to that file, which the weave pairs with it by path.
#[derive(Debug, Default)]
pub struct WeaveExceptions {
    pub added: BTreeSet<String>,
    pub added_from_second_parent: BTreeSet<String>,
    pub by_path: BTreeSet<String>,
}

/// Checks every history pointer of the files of `observed`, the tree of `label`: each (revision,
/// node ID) it holds names, in that revision's tree, a file of the same file ID. Where `expected`
/// gives by path the revision a file's pointer on a line must name, first the first-parent line,
/// then the second-parent line, it checks that too, a zero pointer included: on the first-parent
/// line the last revision before this one that changed the file, on the second-parent line the
/// last revision of the merged branch's line, its latest included, that did. A file the revision
/// added must point to no revision on either line, but one a merge added from its second parent to
/// none on the first-parent line only, its second-parent pointer checked as any other file's
/// ([`WeaveExceptions`]).
pub async fn weave(
    label: &str,
    repository: &Arc<RepositoryContext>,
    observed: &Observed,
    (expected, exceptions): (&[BTreeMap<String, Hash>; 2], &WeaveExceptions),
    trees: &mut StoredTrees,
    violations: &mut Violations,
) {
    for (path, node) in observed.files() {
        let lines = if exceptions.added_from_second_parent.contains(path) {
            report_added_pointers(label, (path, node), 0..1, violations);
            1..2
        } else if exceptions.added.contains(path) {
            report_added_pointers(label, (path, node), 0..2, violations);
            continue;
        } else {
            0..2
        };
        for line in lines {
            let revision = node.history.revision[line];
            if revision.is_zero() {
                continue;
            }
            let pointed = node.history.node[line];
            let stored = match trees.get(repository, revision).await {
                Ok(stored) => stored,
                Err(error) => {
                    violations.push(
                        "weave",
                        format!(
                            "{label}: {path} points on line {line} to {revision}, which can't be \
                             read: {error}"
                        ),
                    );
                    continue;
                }
            };
            match stored.paths.get(&pointed).map(|at| (at, &stored.nodes[at])) {
                Some((_, other)) if !other.directory() && other.file_id() == node.file_id() => {}
                Some((at, other))
                    if line == 1
                        && !other.directory()
                        && at == path
                        && exceptions.by_path.contains(path) => {}
                Some((at, other)) => violations.push(
                    "weave",
                    format!(
                        "{label}: {path} points on line {line} to node {pointed} of {revision}, \
                         {at}, {}",
                        if other.directory() {
                            "a directory".to_string()
                        } else {
                            format!("file ID {} for {}", other.file_id(), node.file_id())
                        }
                    ),
                ),
                None => violations.push(
                    "weave",
                    format!(
                        "{label}: {path} points on line {line} to node {pointed} of {revision}, \
                         which holds no node there"
                    ),
                ),
            }
        }
        for (line, expected) in expected.iter().enumerate() {
            if let Some(revision) = expected.get(path)
                && node.history.revision[line] != *revision
            {
                violations.push(
                    "weave",
                    format!(
                        "{label}: {path} points on line {line} to {}, not {revision}",
                        node.history.revision[line]
                    ),
                );
            }
        }
    }
}

/// Reports as a `weave` violation each history pointer on `lines` of `node`, a file the revision
/// of `label` added at `path`, that names a revision.
fn report_added_pointers(
    label: &str,
    (path, node): (&str, &Stored),
    lines: Range<usize>,
    violations: &mut Violations,
) {
    for line in lines {
        let revision = node.history.revision[line];
        if !revision.is_zero() {
            violations.push(
                "weave",
                format!(
                    "{label}: {path}, which the revision added, points on line {line} to \
                     {revision}"
                ),
            );
        }
    }
}

/// A change as the diff checks compare it: the action, the path, the path moved from, whether it
/// is flagged as modified, and whether it is of a directory.
pub type FileChange = (u16, String, String, bool, bool);

/// The file changes a diff from `from` to `to` reports, as Lore's diff makes them: by path first,
/// a path holding a file on both sides being a modification where its content or its file differs,
/// then the files only one side holds at their paths paired by identity into moves, flagged as
/// modified where the version differs.
pub fn model_file_changes(from: &Tree, to: &Tree) -> BTreeSet<FileChange> {
    let mut changes = BTreeSet::new();
    let mut deleted: HashMap<Key, (&String, u32)> = HashMap::new();
    let mut added: Vec<(&String, super::model::File)> = Vec::new();
    for (path, file) in &from.files {
        match to.files.get(path) {
            Some(other) if other != file => {
                changes.insert((
                    FileAction::Keep as u16,
                    path.clone(),
                    String::new(),
                    true,
                    false,
                ));
            }
            Some(_) => {}
            None => {
                deleted.insert(file.key, (path, file.version));
            }
        }
    }
    for (path, file) in &to.files {
        if !from.files.contains_key(path) {
            added.push((path, *file));
        }
    }
    for (path, file) in added {
        match deleted.remove(&file.key) {
            Some((from_path, version)) => {
                changes.insert((
                    FileAction::Move as u16,
                    path.clone(),
                    from_path.clone(),
                    version != file.version,
                    false,
                ));
            }
            None => {
                changes.insert((
                    FileAction::Add as u16,
                    path.clone(),
                    String::new(),
                    false,
                    false,
                ));
            }
        }
    }
    for (path, _) in deleted.into_values() {
        changes.insert((
            FileAction::Delete as u16,
            path.clone(),
            String::new(),
            false,
            false,
        ));
    }
    changes
}

/// The changes a diff of a staged tree against the tree `from` reports, where the model's tree
/// after the staged changes is `to`. The staged tree holds no content yet, so no modification and
/// no move flagged as modified; it reports a staged move of a directory as the directory's, so no
/// move of a file the directory's move carried, and each directory it adds or deletes.
pub fn model_staged_changes(from: &Tree, to: &Tree) -> BTreeSet<FileChange> {
    let directories = directory_changes(from, to);
    let mut changes: BTreeSet<FileChange> = model_file_changes(from, to)
        .into_iter()
        .filter(|change| change.0 != FileAction::Keep as u16)
        .filter(|change| {
            change.0 != FileAction::Move as u16
                || !moved_with_directory(&change.2, &change.1, &directories.moved)
        })
        .map(|(action, path, from, _, directory)| (action, path, from, false, directory))
        .collect();
    for (old, new) in directories.moved {
        changes.insert((FileAction::Move as u16, new, old, false, true));
    }
    for path in directories.added {
        changes.insert((FileAction::Add as u16, path, String::new(), false, true));
    }
    for path in directories.deleted {
        changes.insert((FileAction::Delete as u16, path, String::new(), false, true));
    }
    changes
}

/// A change of a diff's answer as the diff checks compare it.
fn compared(change: &NodeChange) -> FileChange {
    (
        change.action as u16,
        change.path().as_str().to_string(),
        change
            .move_source()
            .map_or_default(|from| from.as_str().to_string()),
        change.flags.contains(change::Flags::Modify),
        !is_file(change),
    )
}

/// Whether a change of a diff's answer is of a file.
fn is_file(change: &NodeChange) -> bool {
    change.resolved_side().flags.contains(NodeFlags::File)
}

/// Whether a change of a diff's answer changes its file: any action but a keep, or a modification.
fn changes_file(change: &NodeChange) -> bool {
    change.action != FileAction::Keep || change.flags.contains(change::Flags::Modify)
}

/// The file changes among `changes`, a diff's answer, each as often as the answer gives it.
pub fn lore_file_changes(changes: &[NodeChange]) -> Vec<FileChange> {
    changes
        .iter()
        .filter(|change| is_file(change) && changes_file(change))
        .map(compared)
        .collect()
}

/// The file changes and the directories added, deleted or moved among `changes`, a diff's answer,
/// each as often as the answer gives it.
pub fn lore_staged_changes(changes: &[NodeChange]) -> Vec<FileChange> {
    changes
        .iter()
        .filter(|change| {
            if is_file(change) {
                changes_file(change)
            } else {
                change.action != FileAction::Keep
            }
        })
        .map(compared)
        .collect()
}

/// Checks the changes of a diff, `answer`, against the model's: a change the answer gives more
/// than once is a violation too.
pub fn diff(
    label: &str,
    expected: &BTreeSet<FileChange>,
    answer: &[FileChange],
    violations: &mut Violations,
) {
    let mut found: BTreeSet<&FileChange> = BTreeSet::new();
    for change in answer {
        if !found.insert(change) {
            violations.push(
                "diff",
                format!("{label}: {} given again", describe_change(change)),
            );
        }
    }
    for change in expected.iter().filter(|change| !found.contains(change)) {
        violations.push(
            "diff",
            format!("{label}: missing {}", describe_change(change)),
        );
    }
    for change in found.iter().filter(|change| !expected.contains(**change)) {
        violations.push(
            "diff",
            format!("{label}: unexpected {}", describe_change(change)),
        );
    }
}

/// A change, spelled for a finding.
fn describe_change((action, path, from, modified, directory): &FileChange) -> String {
    let kind = if *directory { "directory " } else { "" };
    let mut spelled = if *action == FileAction::Keep as u16 && *modified {
        format!("modify {kind}{path}")
    } else {
        format!("{} {kind}{path}", action_name(*action))
    };
    if !from.is_empty() {
        spelled.push_str(&format!(" from {from}"));
    }
    if *modified && *action != FileAction::Keep as u16 {
        spelled.push_str(" (modified)");
    }
    spelled
}

/// One entry of a file's history as the checks compare it: the revision, the action, the path, and
/// the path moved from.
pub type HistoryEntry = (Hash, u32, String, String);

/// Checks a file's history against the model's.
pub fn history(
    label: &str,
    expected: &[HistoryEntry],
    found: &[HistoryEntry],
    violations: &mut Violations,
) {
    if expected != found {
        violations.push(
            "history",
            format!("{label}: expected {expected:?}, found {found:?}"),
        );
    }
}
