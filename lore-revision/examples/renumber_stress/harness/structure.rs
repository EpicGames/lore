// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The node contract's invariants over a stored revision's tree: the shape, the slots, the names
//! and the unused chain of blocks the state stress suite checks, no full block behind the unused
//! chain's head, and a file ID on every file.

use std::sync::Arc;

use lore_revision::node::NodeBlock;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use super::checks::Violations;
use super::invariants;
use super::invariants::Rules;

/// Checks `state`, the tree of the revision `label`, with every block held in memory through the
/// check, so the checks of the resident blocks reach them all.
pub async fn check(
    label: &str,
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    violations: &mut Violations,
) {
    let mut blocks = Vec::with_capacity(state.block_count());
    for index in 0..state.block_count() {
        blocks.push(
            state
                .block(repository.clone(), index)
                .await
                .expect("Failed to read a block"),
        );
    }
    match invariants::check(state, repository, Rules::CLOSED).await {
        Ok(report) => {
            for (node, record) in &report.nodes {
                if record.is_file() && record.address.context.is_zero() {
                    violations.push(
                        "structure",
                        format!(
                            "{label}: file {} ({node}) has no file ID",
                            report.paths[node]
                        ),
                    );
                }
            }
        }
        Err(found) => {
            for violation in found {
                violations.push("structure", format!("{label}: {violation}"));
            }
        }
    }
    full_behind_head(label, state, &blocks, violations);
}

/// Checks that no full block stands on the unused chain behind its head. The walk stops after as
/// many blocks as the tree holds: a chain that loops is the shared check's to report.
fn full_behind_head(
    label: &str,
    state: &State,
    blocks: &[Arc<NodeBlock>],
    violations: &mut Violations,
) {
    let mut at = state.unused_head() as usize;
    for step in 0..blocks.len() {
        let Some(block) = blocks.get(at) else {
            return;
        };
        let (full, next) = {
            let reader = block.read();
            (
                reader.is_full(),
                reader.node_block().block_unused_next as usize,
            )
        };
        if full && step > 0 {
            violations.push(
                "structure",
                format!("{label}: full block {at} stands behind the unused chain's head"),
            );
        }
        at = next;
    }
}
