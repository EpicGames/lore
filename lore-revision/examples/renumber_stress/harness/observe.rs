// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What Lore stored for a revision, read through the State's public readers: each node by path,
//! with its ID, its record and its file metadata record, and the revision's delta.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::node::Node;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFileMetadata;
use lore_revision::node::NodeFileMetadataBlock;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::node_to_file_metadata;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use super::checks::Violations;

/// A node of a stored tree.
#[derive(Clone, Copy, Debug)]
pub struct Stored {
    pub id: NodeID,
    pub record: Node,
    pub history: NodeFileMetadata,
}

impl Stored {
    pub fn directory(&self) -> bool {
        self.record.is_directory()
    }

    pub fn file_id(&self) -> Context {
        self.record.address.context
    }

    /// The hash of its content's address.
    pub fn hash(&self) -> Hash {
        self.record.address.hash
    }
}

/// A stored tree: its nodes by path, the root left out, and by ID, and each node the walk of the
/// tree met again after it had met it once, at the path it met it again ([`Walk`]).
#[derive(Clone, Debug, Default)]
pub struct Observed {
    pub nodes: BTreeMap<String, Stored>,
    pub paths: BTreeMap<NodeID, String>,
    pub repeats: Vec<(NodeID, String)>,
}

impl Observed {
    /// The files, by path.
    pub fn files(&self) -> impl Iterator<Item = (&String, &Stored)> {
        self.nodes.iter().filter(|(_, node)| !node.directory())
    }

    /// The directories' paths.
    pub fn directories(&self) -> impl Iterator<Item = &String> {
        self.nodes
            .iter()
            .filter(|(_, node)| node.directory())
            .map(|(path, _)| path)
    }

    /// Reports each node the walk of the tree of `label` met again as a `structure` violation: a
    /// node listed under two directories, or a directory below itself.
    pub fn report_repeats(&self, label: &str, violations: &mut Violations) {
        for (id, path) in &self.repeats {
            violations.push(
                "structure",
                format!(
                    "{label}: node {id} is met again at {path}, after {}",
                    self.paths.get(id).map_or("the root", String::as_str)
                ),
            );
        }
    }
}

/// A walk of a tree from its root, which lists each directory it enters once and enters each node
/// once: a node it meets again, as where a directory holds one of its ancestors, it records as
/// repeated and leaves, so a tree whose directories hold an ancestor still ends its walk.
#[derive(Debug)]
pub struct Walk {
    pending: Vec<(NodeID, String)>,
    met: HashSet<NodeID>,
    pub repeats: Vec<(NodeID, String)>,
}

impl Default for Walk {
    fn default() -> Walk {
        Walk {
            pending: vec![(ROOT_NODE, String::new())],
            met: HashSet::from([ROOT_NODE]),
            repeats: Vec::new(),
        }
    }
}

impl Walk {
    /// The next directory to list, with its path, the root's being empty.
    pub fn next_directory(&mut self) -> Option<(NodeID, String)> {
        self.pending.pop()
    }

    /// The path of the child named `name` of the directory at `prefix`.
    pub fn child_path(prefix: &str, name: &str) -> String {
        if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        }
    }

    /// Meets `child` at `path`, a directory where `directory` says so, answering whether the walk
    /// meets it for the first time. A directory met for the first time it lists later; a node met
    /// before it records as repeated at `path`.
    pub fn visit(&mut self, child: NodeID, path: &str, directory: bool) -> bool {
        let first = self.met.insert(child);
        if !first {
            self.repeats.push((child, path.to_string()));
        } else if directory {
            self.pending.push((child, path.to_string()));
        }
        first
    }
}

/// Reads every node of `state`'s tree by walking it from the root, those a staged tree holds staged
/// for deletion included, each once: a node the walk meets again it records in
/// [`Observed::repeats`] and doesn't enter or record again ([`Walk`]).
pub async fn observe(repository: &Arc<RepositoryContext>, state: &State) -> Observed {
    let mut observed = Observed::default();
    let mut walk = Walk::default();
    while let Some((parent, prefix)) = walk.next_directory() {
        let children = state
            .node_children(repository.clone(), parent)
            .await
            .expect("Failed to list the children");
        for child in children {
            let name = state
                .node_name_clone(repository.clone(), child)
                .await
                .expect("Failed to read a name");
            let path = Walk::child_path(&prefix, &name);
            let node = state
                .node(repository.clone(), child)
                .await
                .expect("Failed to read a node");
            if !walk.visit(child, &path, node.is_directory()) {
                continue;
            }
            let metadata_node = node_to_file_metadata(child);
            let block = state
                .block_file_metadata(
                    repository.clone(),
                    NodeFileMetadataBlock::index(metadata_node),
                )
                .await
                .expect("Failed to read the file metadata");
            let history = *block.read().node(NodeFileMetadata::index(metadata_node));
            observed.paths.insert(child, path.clone());
            observed.nodes.insert(
                path,
                Stored {
                    id: child,
                    record: node,
                    history,
                },
            );
        }
    }
    observed.repeats = walk.repeats;
    observed
}

/// The entries of `state`'s delta, in the order it stores them.
pub async fn delta(repository: &Arc<RepositoryContext>, state: &State) -> Vec<NodeDelta> {
    state
        .delta_block(repository.clone())
        .await
        .expect("Failed to read the delta")
        .to_aligned::<NodeDelta>()
        .as_type_slice::<NodeDelta>()
        .to_vec()
}
