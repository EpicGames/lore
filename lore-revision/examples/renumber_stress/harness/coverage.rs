// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a run covered, printed as `COVERAGE` lines, and where it fell short of what a case asked.

use std::collections::BTreeMap;

use super::checks::Violations;

/// What a run covered, by name, and which renumberings each kind of step got.
#[derive(Debug, Default)]
pub struct Coverage {
    pub counts: BTreeMap<String, u64>,
    /// Each renumbering a kind of step asks, by name, and whether a case of that kind got it.
    pub asked: BTreeMap<String, bool>,
}

/// One shortfall of what a case asked: a renumbering left out where a block could give up no slot,
/// a neighbor that took another slot than one left for it, or a merge's renumbering of a node the
/// merge holds neither at its path nor by the file ID of any of its files.
#[derive(Debug)]
pub struct Shortfall {
    /// What fell short, naming its case.
    pub detail: String,
    /// Whether it is a renumbering the commit left out because no block could give it a slot: the
    /// block it asked for, or, for a renumbering into another block, every other block. A block
    /// gives up a slot only with two free, or with one as the head of the unused chain, so what the
    /// rest of the commit adds or renumbers can leave it none.
    pub no_free_slot: bool,
}

impl Coverage {
    /// Counts one of `name`.
    pub fn count(&mut self, name: String) {
        *self.counts.entry(name).or_default() += 1;
    }

    /// How many of `name` were counted.
    pub fn count_of(&self, name: &str) -> u64 {
        self.counts.get(name).copied().unwrap_or_default()
    }

    /// Counts `shortfall` under `name` and reports it: as a `coverage` violation, but for a
    /// renumbering the commit left out because no block could give it a slot, which is noted as a
    /// shortfall ([`Violations::note_shortfall`]).
    pub fn fall_short(&mut self, name: String, shortfall: Shortfall, violations: &mut Violations) {
        self.count(name);
        if shortfall.no_free_slot {
            violations.note_shortfall(&shortfall.detail);
        } else {
            violations.push("coverage", shortfall.detail);
        }
    }

    /// Notes that a step asked the renumbering `kind` names, and whether it `got` it.
    pub fn ask(&mut self, kind: String, got: bool) {
        *self.asked.entry(kind).or_default() |= got;
    }
}
