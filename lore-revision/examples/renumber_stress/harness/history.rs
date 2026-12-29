// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A file's history as `lore file history` reports it, and as the model expects it.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::change::FileAction;
use lore_revision::event::LoreEvent;
use lore_revision::file;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreFileAction;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;

use super::checks::HistoryEntry;
use super::checks::Violations;
use super::instance::Instance;
use super::model::Change;
use super::model::Key;
use super::model::Tree;

/// The history of the file at `path` from `revision`, each entry's revision, action, path and the
/// path a move took it from. It runs in an execution of its own, whose events it collects.
pub async fn file_history(instance: &Instance, revision: Hash, path: &str) -> Vec<HistoryEntry> {
    let recorded = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorder = recorded.clone();
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default().set_offline(),
        EventDispatcher::new(Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::FileHistory(entry) = event {
                recorder.lock().push((
                    entry.revision,
                    entry.action as u32,
                    entry.path.to_string(),
                    entry.from_path.to_string(),
                ));
            }
        }))),
    ));
    LORE_CONTEXT
        .scope(
            execution.clone(),
            Box::pin(file::history::history_stacked_in_debug(
                instance.repository.clone(),
                instance.path.join(path).to_string_lossy().into_owned(),
                file::history::HistoryOptions {
                    revision: Some(revision.to_string()),
                    branch: None,
                    length: 0,
                    depth: 0,
                },
            )),
        )
        .await
        .expect("Failed to read the file history");
    execution.dispatcher.drain().await;
    std::mem::take(&mut *recorded.lock())
}

/// A revision of a line of history the model follows: its signature, its tree, its first parent
/// among the line's revisions, its second parent where it merged one, and the change it made to
/// each file from its first parent.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub revision: Hash,
    pub tree: Tree,
    pub parent: Option<usize>,
    pub merged: Option<usize>,
    /// The files a merge's delta records as changed though their state is the first parent's
    /// (`MergeChanges::tracked`), which the weave and file history treat as changed in it.
    pub recorded_tracked: BTreeSet<Key>,
    /// The change the revision made to each file it changed from its first parent's tree; for a
    /// revision with no parent, the add of every file it holds.
    pub changes: HashMap<Key, Change>,
    /// The files its tree holds.
    pub held: HashSet<Key>,
}

/// The revisions a run committed, in the order it committed them.
#[derive(Clone, Debug, Default)]
pub struct Revisions {
    pub recorded: Vec<Recorded>,
}

impl Revisions {
    /// Records `revision` with `tree`, on `parent` and merging `merged`, answering its index.
    pub fn push(
        &mut self,
        revision: Hash,
        tree: Tree,
        parent: Option<usize>,
        merged: Option<usize>,
    ) -> usize {
        let changes = match parent {
            Some(parent) => super::model::diff(&self.recorded[parent].tree, &tree),
            None => super::model::diff(&Tree::default(), &tree),
        }
        .into_iter()
        .map(|change| (change.key(), change))
        .collect();
        let held = tree.files.values().map(|file| file.key).collect();
        self.recorded.push(Recorded {
            revision,
            tree,
            parent,
            merged,
            recorded_tracked: BTreeSet::new(),
            changes,
            held,
        });
        self.recorded.len() - 1
    }

    /// The change revision `index` made to file `key` from its first parent, where it made one.
    pub fn change(&self, index: usize, key: Key) -> Option<&Change> {
        self.recorded[index].changes.get(&key)
    }

    /// The revision the history pointer of file `key` on the first-parent line of revision `index`
    /// names: the last revision before it on that line that changed the file, or whose delta
    /// recorded it as changed though its state was the first parent's
    /// ([`Recorded::recorded_tracked`]). `None` where no such revision holds the file, or `index`
    /// added it.
    pub fn first_parent_pointer(&self, index: usize, key: Key) -> Option<Hash> {
        if matches!(self.change(index, key), Some(Change::Add { .. })) {
            return None;
        }
        self.last_change_from(self.recorded[index].parent, key)
    }

    /// The revision the history pointer of file `key` on the second-parent line of merge `index`
    /// names: the last revision on its second parent's first-parent line, the second parent
    /// included, that changed the file or whose delta recorded it as changed though its state was
    /// the first parent's ([`Recorded::recorded_tracked`]). The model knows it where the second
    /// parent holds the file, and the merge or the second parent changed it. `None` where `index`
    /// merged nothing, or the model knows no pointer.
    pub fn second_parent_pointer(&self, index: usize, key: Key) -> Option<Hash> {
        let recorded = &self.recorded[index];
        let merged = recorded.merged?;
        let second = &self.recorded[merged];
        let changed =
            |at: &Recorded| at.changes.contains_key(&key) || at.recorded_tracked.contains(&key);
        if !second.held.contains(&key) || !(changed(recorded) || changed(second)) {
            return None;
        }
        self.last_change_from(Some(merged), key)
    }

    /// The last revision from `from` back along the first-parent line, `from` included, that
    /// changed file `key` or whose delta recorded it as changed though its state was the first
    /// parent's.
    fn last_change_from(&self, from: Option<usize>, key: Key) -> Option<Hash> {
        let mut at = from;
        while let Some(revision) = at {
            let recorded = &self.recorded[revision];
            if recorded.changes.contains_key(&key) || recorded.recorded_tracked.contains(&key) {
                return Some(recorded.revision);
            }
            at = recorded.parent;
        }
        None
    }

    /// Whether revision `index` is a merge that added file `key` from its second parent, which
    /// holds the file.
    pub fn added_from_second_parent(&self, index: usize, key: Key) -> bool {
        matches!(self.change(index, key), Some(Change::Add { .. }))
            && self.recorded[index]
                .merged
                .is_some_and(|merged| self.recorded[merged].held.contains(&key))
    }

    /// The record of `revision` where it is a merge whose delta records file `key` as changed
    /// though its state is the first parent's ([`Recorded::recorded_tracked`]), so the file's
    /// history may list it where the model doesn't.
    fn tracked_unchanged(&self, revision: Hash, key: Key) -> Option<&Recorded> {
        self.recorded.iter().find(|recorded| {
            recorded.revision == revision
                && recorded.recorded_tracked.contains(&key)
                && !recorded.changes.contains_key(&key)
        })
    }

    /// `found`, the history of file `key` that `label` names, without the entries the model
    /// leaves out: those at a revision whose delta records the file as changed though its state
    /// is the first parent's ([`Self::tracked_unchanged`]). It takes one entry at each such
    /// revision, a keep at the path the model holds the file at there, with no path moved from,
    /// and reports any other entry at such a revision as a `history` violation.
    pub fn without_tracked_unchanged(
        &self,
        key: Key,
        found: Vec<HistoryEntry>,
        label: &str,
        violations: &mut Violations,
    ) -> Vec<HistoryEntry> {
        let mut taken = HashSet::new();
        let mut left = Vec::with_capacity(found.len());
        for entry in found {
            let Some(recorded) = self.tracked_unchanged(entry.0, key) else {
                left.push(entry);
                continue;
            };
            let path = recorded.tree.path_of(key);
            let keep = LoreFileAction::from(FileAction::Keep) as u32;
            let kept =
                path.is_some_and(|path| path == entry.2) && entry.1 == keep && entry.3.is_empty();
            if !kept || !taken.insert(entry.0) {
                violations.push(
                    "history",
                    format!(
                        "{label}: {entry:?} at a merge that records the file as changed though it \
                         keeps the first parent's state, at {}",
                        path.unwrap_or("no path")
                    ),
                );
            }
        }
        left
    }

    /// The history the model expects of file `key` from revision `index`: from `index` back along
    /// the first-parent line, each revision that changed the file, a move of a directory above it
    /// included, to the one that added it. A merge that added the file from its second parent
    /// isn't reported, and the walk goes on along the second parent's line.
    pub fn expected_history(&self, index: usize, key: Key) -> Vec<HistoryEntry> {
        let mut entries = Vec::new();
        let mut at = Some(index);
        while let Some(revision) = at {
            if let Some(change) = self.change(revision, key) {
                if self.added_from_second_parent(revision, key) {
                    at = self.recorded[revision].merged;
                    continue;
                }
                let signature = self.recorded[revision].revision;
                let entry = match change {
                    Change::Add { path, .. } => (FileAction::Add, path.clone(), String::new()),
                    Change::Delete { path, .. } => {
                        (FileAction::Delete, path.clone(), String::new())
                    }
                    Change::Modify { path, .. } => (FileAction::Keep, path.clone(), String::new()),
                    Change::Move { from, to, .. } => (FileAction::Move, to.clone(), from.clone()),
                };
                entries.push((
                    signature,
                    LoreFileAction::from(entry.0) as u32,
                    entry.1,
                    entry.2,
                ));
                if matches!(change, Change::Add { .. }) {
                    break;
                }
            }
            at = self.recorded[revision].parent;
        }
        entries
    }
}
