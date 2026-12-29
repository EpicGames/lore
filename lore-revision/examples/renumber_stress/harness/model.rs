// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The model: trees of files tracked by an identity of the model's own and a content version,
//! with no node IDs and no file IDs. Every expected result comes from it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

/// A file's identity in the model: the same file across moves, edits and renumberings.
pub type Key = u32;

/// A file the model holds: its identity and the version of its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct File {
    pub key: Key,
    pub version: u32,
}

/// The content of `file`, distinct for each version, which no two files share. It is a few bytes,
/// which Lore stores as one fragment, so its address hash is the BLAKE3 hash of those bytes, as the
/// tree check expects ([`super::checks::tree`]).
pub fn content(file: File) -> String {
    format!("version {}\n", file.version)
}

/// A tree: each file's path and what it holds. Its directories are its files' ancestors, so a
/// directory holds at least one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    pub files: BTreeMap<String, File>,
}

impl Tree {
    /// Each file's path by its identity.
    pub fn paths(&self) -> HashMap<Key, &str> {
        self.files
            .iter()
            .map(|(path, file)| (file.key, path.as_str()))
            .collect()
    }

    /// The path the file `key` stands at, if the tree holds it.
    pub fn path_of(&self, key: Key) -> Option<&str> {
        self.files
            .iter()
            .find(|(_, file)| file.key == key)
            .map(|(path, _)| path.as_str())
    }

    /// The tree's directories, the root left out.
    pub fn directories(&self) -> BTreeSet<String> {
        let mut directories = BTreeSet::new();
        for path in self.files.keys() {
            let mut at = path.as_str();
            while let Some((parent, _)) = at.rsplit_once('/') {
                if !directories.insert(parent.to_string()) {
                    break;
                }
                at = parent;
            }
        }
        directories
    }

    /// The files below directory `directory`, by path.
    pub fn below<'a>(&'a self, directory: &'a str) -> impl Iterator<Item = (&'a String, &'a File)> {
        self.files
            .range(format!("{directory}/")..)
            .take_while(move |(path, _)| {
                path.strip_prefix(directory)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
    }
}

/// What happened to one file between two trees.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    Add {
        path: String,
        key: Key,
    },
    Delete {
        path: String,
        key: Key,
    },
    Modify {
        path: String,
        key: Key,
    },
    Move {
        from: String,
        to: String,
        key: Key,
        modified: bool,
    },
}

impl Change {
    /// The file the change is of.
    pub fn key(&self) -> Key {
        match self {
            Change::Add { key, .. }
            | Change::Delete { key, .. }
            | Change::Modify { key, .. }
            | Change::Move { key, .. } => *key,
        }
    }
}

/// The changes of each file from `from` to `to`, by identity: a file in both at another path is a
/// move, modified where its version differs too.
pub fn diff(from: &Tree, to: &Tree) -> Vec<Change> {
    let before: HashMap<Key, (&str, u32)> = from
        .files
        .iter()
        .map(|(path, file)| (file.key, (path.as_str(), file.version)))
        .collect();
    let after: HashMap<Key, (&str, u32)> = to
        .files
        .iter()
        .map(|(path, file)| (file.key, (path.as_str(), file.version)))
        .collect();
    let mut changes = Vec::new();
    for (&key, &(path, version)) in &after {
        match before.get(&key) {
            None => changes.push(Change::Add {
                path: path.to_string(),
                key,
            }),
            Some(&(from_path, from_version)) if from_path != path => changes.push(Change::Move {
                from: from_path.to_string(),
                to: path.to_string(),
                key,
                modified: from_version != version,
            }),
            Some(&(_, from_version)) if from_version != version => changes.push(Change::Modify {
                path: path.to_string(),
                key,
            }),
            Some(_) => {}
        }
    }
    for (&key, &(path, _)) in &before {
        if !after.contains_key(&key) {
            changes.push(Change::Delete {
                path: path.to_string(),
                key,
            });
        }
    }
    changes.sort();
    changes
}

/// Where a file stands on one side of a merge: absent, or at a path with a version.
type Side = Option<(String, u32)>;

/// How a conflict is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// The branch merged into keeps its path and content.
    Mine,
    /// The merged branch's path and content are taken.
    Theirs,
    /// The file at the path the merge staged the conflict at is edited by hand and resolved
    /// there, by a plain `lore branch merge resolve <path>`.
    Edited,
}

/// What merging `source` into `target`, from their base `base`, leaves: the tree with every
/// conflict resolved, the files in conflict, the side each conflict was resolved to, and the file
/// each conflict resolved as [`Resolution::Edited`] leaves, by each file in that conflict.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    pub tree: Tree,
    pub conflicts: BTreeSet<Key>,
    pub resolved: BTreeMap<Key, Resolution>,
    pub edited: BTreeMap<Key, File>,
}

/// What kind of conflict a file is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Conflict {
    /// One side deleted the file and the other changed it.
    Existence,
    /// Both sides edited it to different content.
    Content,
    /// Both sides moved it to different paths.
    Path,
}

/// Merges `source` into `target` from `base`, file by file:
///
/// - a file only one side changed takes that side's change;
/// - a file both sides deleted is deleted;
/// - a file one side deleted and the other changed is a conflict;
/// - a file both sides changed takes the path of the side that moved it and the content of the
///   side that edited it, and is a conflict where both moved it to different paths or both
///   edited it to different content;
/// - a file only one side added is added;
/// - files the merge would place at one path, as two adds of one path, are each a conflict.
///
/// A conflict is resolved as `resolution` asks, as `lore branch merge resolve` resolves it:
/// [`Resolution::Mine`] takes the target's path and content, a move of the file or of its
/// directory on the source left out, or no file where the target deleted it;
/// [`Resolution::Theirs`] takes the source's alike; [`Resolution::Edited`] keeps the file at the
/// path the merge staged the conflict at ([`staged_at`]), with the content `edit` gives it. Where
/// both sides hold the same file, it stays that file. Where they hold different files at one path,
/// as two adds of one path, the target's file stays there with the content the resolution takes,
/// its own, the source's, or the content `edit` gives it, and the source's file is in no path of
/// the tree. No resolution leaves one file at two paths.
pub fn merge(
    base: &Tree,
    source: &Tree,
    target: &Tree,
    resolution: impl Fn(Key) -> Resolution,
    mut edit: impl FnMut(File) -> File,
) -> Merged {
    let sides = |tree: &Tree| -> HashMap<Key, (String, u32)> {
        tree.files
            .iter()
            .map(|(path, file)| (file.key, (path.clone(), file.version)))
            .collect()
    };
    let (base_files, source_files, target_files) = (sides(base), sides(source), sides(target));
    let keys: BTreeSet<Key> = base_files
        .keys()
        .chain(source_files.keys())
        .chain(target_files.keys())
        .copied()
        .collect();
    let mut merged = Merged::default();
    let mut placed: Vec<(Key, Side)> = Vec::with_capacity(keys.len());
    for key in keys {
        let base_side: Side = base_files.get(&key).cloned();
        let source_side: Side = source_files.get(&key).cloned();
        let target_side: Side = target_files.get(&key).cloned();
        let (side, conflict) = merge_file(&base_side, &source_side, &target_side);
        if conflict.is_none() {
            placed.push((key, side));
            continue;
        }
        merged.conflicts.insert(key);
        let chosen = resolution(key);
        merged.resolved.insert(key, chosen);
        let side = match chosen {
            Resolution::Mine => target_side,
            Resolution::Theirs => source_side,
            Resolution::Edited => {
                let (path, version) = staged_at(&source_side, &target_side);
                let file = edit(File { key, version });
                merged.edited.insert(key, file);
                Some((path, file.version))
            }
        };
        placed.push((key, side));
    }
    let mut at: BTreeMap<String, Vec<Key>> = BTreeMap::new();
    for (key, side) in &placed {
        if let Some((path, _)) = side {
            at.entry(path.clone()).or_default().push(*key);
        }
    }
    for (key, side) in &placed {
        let Some((path, version)) = side else {
            continue;
        };
        let holders = &at[path];
        if holders.len() == 1 {
            merged.tree.files.insert(
                path.clone(),
                File {
                    key: *key,
                    version: *version,
                },
            );
            continue;
        }
        merged.conflicts.extend(holders.iter().copied());
        let in_target = target_files.get(key).is_some_and(|(held, _)| held == path);
        if !in_target {
            continue;
        }
        for holder in holders {
            merged.resolved.insert(*holder, resolution(*holder));
        }
        let kept = File {
            key: *key,
            version: *version,
        };
        let file = if resolution(*key) == Resolution::Edited {
            let file = edit(kept);
            for holder in holders {
                merged.edited.insert(*holder, file);
            }
            file
        } else {
            let theirs = holders.iter().find_map(|other| {
                (resolution(*other) == Resolution::Theirs)
                    .then(|| source_files.get(other))
                    .flatten()
                    .filter(|(held, _)| held == path)
                    .map(|(_, version)| *version)
            });
            File {
                key: *key,
                version: theirs.unwrap_or(*version),
            }
        };
        merged.tree.files.insert(path.clone(), file);
    }
    merged
}

/// Where the merge stages a file in conflict, and the version it holds there: where the merged
/// branch, `source`, holds it, as the merge stages the merged branch's side of a conflict beside
/// the current branch's file, else where the current branch, `target`, does.
fn staged_at(source: &Side, target: &Side) -> (String, u32) {
    source
        .as_ref()
        .or(target.as_ref())
        .cloned()
        .expect("A conflict over a file a side holds")
}

/// The side one file merges to, and the conflict it is in, if any.
fn merge_file(base: &Side, source: &Side, target: &Side) -> (Side, Option<Conflict>) {
    if source == base {
        return (target.clone(), None);
    }
    if target == base {
        return (source.clone(), None);
    }
    match (base, source, target) {
        (_, None, None) => (None, None),
        (Some(_), None, Some(_)) | (Some(_), Some(_), None) => {
            (target.clone(), Some(Conflict::Existence))
        }
        (Some((base_path, base_version)), Some((source_path, source_version)), Some(target)) => {
            let (target_path, target_version) = target;
            let path_conflict =
                source_path != base_path && target_path != base_path && source_path != target_path;
            let version_conflict = *source_version != *base_version
                && *target_version != *base_version
                && source_version != target_version;
            let path = if source_path != base_path {
                source_path
            } else {
                target_path
            };
            let version = if *source_version != *base_version {
                *source_version
            } else {
                *target_version
            };
            let conflict = if path_conflict {
                Some(Conflict::Path)
            } else if version_conflict {
                Some(Conflict::Content)
            } else {
                None
            };
            (Some((path.clone(), version)), conflict)
        }
        // Both sides added the file, which no case makes.
        (None, _, _) => (source.clone(), None),
    }
}
