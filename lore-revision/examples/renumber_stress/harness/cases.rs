// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The cases: a subject, a file or a directory holding two files, in a directory of its own, and
//! the steps that change it, each an action and the slot its node takes in the step's commit.
//!
//! Each case lives in `c<id>/`: the subject starts at `c<id>/a/s.txt`, or `c<id>/a/d/` holding
//! `x.txt` and `y.txt`, beside `c<id>/a/n.txt`, a neighbor no step changes, and `c<id>/b/m.txt`,
//! which keeps the directory a move across goes to. The setup leaves a free slot per case where
//! `c<id>/f.txt` stood, so most blocks can give up a slot.

use std::collections::BTreeSet;
use std::collections::HashMap;

use lore_revision::commit::test_util::RenumberTarget;
use lore_revision::commit::test_util::Renumbering;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;

use super::model::File;
use super::model::Key;
use super::model::Tree;
use super::model::content;
use super::observe::Observed;

/// What a step does to its case's subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Leaves it as it is.
    Keep,
    /// Adds it where it last stood, or at its first path.
    Add,
    Delete,
    /// Edits it: a file's content, or a directory's first file.
    Modify,
    /// Renames it in its directory.
    MoveWithin,
    /// Moves it to the case's other directory, under a new name.
    MoveAcross,
    /// Renames it in its directory, staging the move, and edits it.
    MoveModify,
    /// Renames a file in its directory, marking the move dirty rather than staging it, and edits
    /// it, so staging it stages the move with the modification beside it
    /// (`State::staged_edit_flags`). Only a file subject takes it.
    DirtyMoveModify,
}

pub const ACTIONS: [Action; 8] = [
    Action::Keep,
    Action::Add,
    Action::Delete,
    Action::Modify,
    Action::MoveWithin,
    Action::MoveAcross,
    Action::MoveModify,
    Action::DirtyMoveModify,
];

impl Action {
    /// Whether the action edits the subject's content: a file's, or a directory's first file's.
    pub fn edits(self) -> bool {
        matches!(
            self,
            Action::Modify | Action::MoveModify | Action::DirtyMoveModify
        )
    }

    /// Whether the action renames the subject in its directory.
    pub fn moves_within(self) -> bool {
        matches!(
            self,
            Action::MoveWithin | Action::MoveModify | Action::DirtyMoveModify
        )
    }
}

/// The slot a node of the subject takes in the step's commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Slot {
    /// The slot it holds: no renumbering.
    Same,
    /// Another slot of the subject's block.
    SameBlock,
    /// A slot of another block than the subject's.
    OtherBlock,
    /// A slot of a block the commit adds.
    FreshBlock,
    /// Another slot of its block for the first file of a directory subject, `x.txt`, the
    /// directory keeping its node: a file its directory's move carries, given a new ID. Only a
    /// directory subject takes it, and the other `Inner` slots.
    InnerSameBlock,
    /// A slot of another block than its own for the first file of a directory subject.
    InnerOtherBlock,
    /// A slot of a block the commit adds for the first file of a directory subject.
    InnerFreshBlock,
    /// A slot of another block for a directory subject, and then one of another block than its
    /// own for its first file: a directory and its file renumbered in one commit.
    DirectoryAndInner,
}

pub const SLOTS: [Slot; 8] = [
    Slot::Same,
    Slot::SameBlock,
    Slot::OtherBlock,
    Slot::FreshBlock,
    Slot::InnerSameBlock,
    Slot::InnerOtherBlock,
    Slot::InnerFreshBlock,
    Slot::DirectoryAndInner,
];

/// A node of the subject a renumbering moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renumbers {
    /// The subject's own node: a file's, or a directory's.
    Subject,
    /// The first file of a directory subject.
    FirstFile,
}

/// The block a renumbering puts its node in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// The node's own block, in another slot.
    Same,
    /// Another block than the node's.
    Other,
    /// A block the commit adds.
    Fresh,
}

impl Block {
    /// The target that asks a commit for a slot of this block.
    pub fn target(self) -> RenumberTarget {
        match self {
            Block::Same => RenumberTarget::SameBlock,
            Block::Other => RenumberTarget::OtherBlock,
            Block::Fresh => RenumberTarget::FreshBlock,
        }
    }
}

impl Slot {
    /// The renumberings the slot asks of a commit, in the order it asks them: the node each moves
    /// and the block it puts it in.
    pub fn renumberings(self) -> &'static [(Renumbers, Block)] {
        match self {
            Slot::Same => &[],
            Slot::SameBlock => &[(Renumbers::Subject, Block::Same)],
            Slot::OtherBlock => &[(Renumbers::Subject, Block::Other)],
            Slot::FreshBlock => &[(Renumbers::Subject, Block::Fresh)],
            Slot::InnerSameBlock => &[(Renumbers::FirstFile, Block::Same)],
            Slot::InnerOtherBlock => &[(Renumbers::FirstFile, Block::Other)],
            Slot::InnerFreshBlock => &[(Renumbers::FirstFile, Block::Fresh)],
            Slot::DirectoryAndInner => &[
                (Renumbers::Subject, Block::Other),
                (Renumbers::FirstFile, Block::Other),
            ],
        }
    }

    /// Whether the slot renumbers a directory subject's first file, which only a directory
    /// subject has.
    pub fn renumbers_first_file(self) -> bool {
        self.renumberings()
            .iter()
            .any(|(node, _)| *node == Renumbers::FirstFile)
    }
}

/// What a case's subject is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subject {
    File,
    /// A directory holding two files.
    Directory,
}

/// One step of a case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Step {
    pub action: Action,
    pub slot: Slot,
    /// Whether the neighbor takes the slot the subject's last renumbered node leaves, or after
    /// the subject's deletion a slot of its block the commit freed: an ID a node of the first
    /// parent held names another file in the next revision.
    pub reuse: bool,
}

impl Step {
    /// The step that leaves the subject as it is and renumbers nothing.
    pub const KEEP: Step = Step {
        action: Action::Keep,
        slot: Slot::Same,
        reuse: false,
    };

    /// Whether the step applies to `subject` where it is `present`, and whether it leaves it
    /// present.
    pub fn applies(self, subject: Subject, present: bool) -> Option<bool> {
        let after = match self.action {
            Action::Keep => present,
            Action::Add if !present => true,
            Action::Delete if present => false,
            Action::DirtyMoveModify if present && subject == Subject::File => true,
            Action::Modify | Action::MoveWithin | Action::MoveAcross | Action::MoveModify
                if present =>
            {
                true
            }
            _ => return None,
        };
        if self.slot.renumbers_first_file() && subject != Subject::Directory {
            return None;
        }
        if self.renumbers() && !after {
            return None;
        }
        if self.reuse && !(self.renumbers() || self.action == Action::Delete) {
            return None;
        }
        Some(after)
    }

    /// Whether the step gives a node of the subject another slot.
    pub fn renumbers(self) -> bool {
        self.slot != Slot::Same
    }

    /// A short label of the step.
    pub fn label(self) -> String {
        format!(
            "{:?}/{:?}{}",
            self.action,
            self.slot,
            if self.reuse { "/reuse" } else { "" }
        )
    }
}

/// The steps a run's cases are made of: the slots a step's node may take, and whether a step may
/// have the neighbor take a slot the subject leaves.
#[derive(Clone, Copy, Debug)]
pub struct StepSet {
    pub slots: &'static [Slot],
    pub reuses: &'static [bool],
}

impl StepSet {
    /// Every step: every slot, each with and without the neighbor's reuse.
    pub const EVERY: StepSet = StepSet {
        slots: &SLOTS,
        reuses: &[false, true],
    };

    /// The steps that change no node ID, which check the model against what Lore does with none.
    pub const NO_RENUMBERING: StepSet = StepSet {
        slots: &[Slot::Same],
        reuses: &[false],
    };

    /// Every step of the set that applies to `subject` where it is `present`.
    pub fn steps(self, subject: Subject, present: bool) -> Vec<Step> {
        let mut steps = Vec::new();
        for action in ACTIONS {
            for &slot in self.slots {
                for &reuse in self.reuses {
                    let step = Step {
                        action,
                        slot,
                        reuse,
                    };
                    if step.applies(subject, present).is_some() {
                        steps.push(step);
                    }
                }
            }
        }
        steps
    }

    /// The steps of the set a merge's commit takes for `subject`, which the merge leaves present:
    /// the subject kept, its node renumbered each way the set does, or not.
    pub fn merge_steps(self, subject: Subject) -> Vec<Step> {
        self.steps(subject, true)
            .into_iter()
            .filter(|step| step.action == Action::Keep)
            .collect()
    }

    /// The steps of the set a branch takes, for either subject, present or not.
    pub fn every_step(self) -> Vec<Step> {
        let mut steps = Vec::new();
        for subject in [Subject::File, Subject::Directory] {
            for present in [true, false] {
                steps.extend(self.steps(subject, present));
            }
        }
        steps
    }
}

/// The coverage counters, their names starting with `prefix`, that a run of every case made of
/// `steps` must raise above zero: each slot a step renumbers to, a reuse of the slot a
/// renumbering left where a step renumbers and reuses, and a reuse after a deletion where a step
/// deletes and reuses.
pub fn promised(steps: &[Step], prefix: &str) -> BTreeSet<String> {
    let mut promised = BTreeSet::new();
    for step in steps {
        if step.renumbers() {
            promised.insert(format!("{prefix}renumbered {:?}", step.slot));
        }
        if step.reuse {
            promised.insert(format!(
                "{prefix}{}",
                if step.renumbers() {
                    REUSED
                } else {
                    REUSED_AFTER_DELETE
                }
            ));
        }
    }
    promised
}

/// The coverage counter of a neighbor that took the slot a renumbered node left.
pub const REUSED: &str = "reused the slot left";

/// The coverage counter of a neighbor that, after its subject's deletion, took a slot the commit
/// freed.
pub const REUSED_AFTER_DELETE: &str = "reused a slot after a deletion";

/// A change to the working tree.
#[derive(Clone, Debug)]
pub enum Op {
    /// Moves the file or directory at the first path to the second, staged as a move.
    Move(String, String),
    /// Moves the file at the first path to the second, the move marked dirty and not staged.
    DirtyMove(String, String),
    /// Writes the content to the file at the path.
    Write(String, String),
    /// Removes the file or directory at the path.
    Remove(String),
}

/// The counters that keep identities and versions distinct across every branch of a run.
#[derive(Debug, Default)]
pub struct Counters {
    next_key: Key,
    next_version: u32,
    /// The version each named edit gave its file ([`Counters::edited_as`]).
    named: HashMap<(Key, String, usize), u32>,
}

impl Counters {
    /// A new file, at its first version.
    pub fn new_file(&mut self) -> File {
        self.next_key += 1;
        self.next_version += 1;
        File {
            key: self.next_key,
            version: self.next_version,
        }
    }

    /// The next version of `file`.
    pub fn edited(&mut self, file: File) -> File {
        self.next_version += 1;
        File {
            key: file.key,
            version: self.next_version,
        }
    }

    /// The version an edit of `file` named `(tag, index)`, a line's tag for its edits and a
    /// step's index, gives it: a new version for the first edit of the file with that name, and
    /// the same for every edit after it, so two branches that name their edits alike write the
    /// same content.
    pub fn edited_as(&mut self, file: File, (tag, index): (&str, usize)) -> File {
        let name = (file.key, tag.to_string(), index);
        if let Some(&version) = self.named.get(&name) {
            return File {
                key: file.key,
                version,
            };
        }
        let edited = self.edited(file);
        self.named.insert(name, edited.version);
        edited
    }
}

/// What a step armed among its commit's renumberings: the index of the first, where it armed one,
/// the step's others following it, where it deleted the subject, the node IDs the subject held in
/// the first parent, the subject of the case it armed them for, and where the neighbor takes a
/// slot after the subject's deletion, the block it asked that slot of.
#[derive(Clone, Debug)]
pub struct Armed {
    pub at: usize,
    pub left: Vec<NodeID>,
    pub subject: Subject,
    pub reuse_block: Option<usize>,
}

/// `renumberings`, those the steps of `asked` armed, in the order a commit makes them: first the
/// neighbors that take a slot a deletion left, while each block's latest freed slots are those
/// the commit's deletions left, then the rest in their order. Each step's [`Armed::at`] and each
/// [`RenumberTarget::BlockLeftBy`] is moved with the renumbering it names.
pub fn deletions_first(
    renumberings: Vec<Renumbering>,
    asked: &mut [(usize, Step, Armed)],
) -> Vec<Renumbering> {
    let first: BTreeSet<usize> = asked
        .iter()
        .filter(|(_, step, _)| step.reuse && !step.renumbers())
        .map(|(_, _, armed)| armed.at)
        .collect();
    let order: Vec<usize> = first
        .iter()
        .copied()
        .chain((0..renumberings.len()).filter(|index| !first.contains(index)))
        .collect();
    let mut moved_to = vec![0; renumberings.len()];
    for (to, &from) in order.iter().enumerate() {
        moved_to[from] = to;
    }
    for (_, step, armed) in asked.iter_mut() {
        if step.renumbers() || step.reuse {
            armed.at = moved_to[armed.at];
        }
    }
    let mut slots: Vec<Option<Renumbering>> = renumberings.into_iter().map(Some).collect();
    order
        .iter()
        .map(|&from| {
            let mut renumbering = slots[from].take().expect("Each renumbering once");
            if let RenumberTarget::BlockLeftBy(index) = renumbering.to {
                renumbering.to = RenumberTarget::BlockLeftBy(moved_to[index]);
            }
            renumbering
        })
        .collect()
}

/// The names a step gives what it makes: the line's tag for the subject's new name where it
/// moves, the line's tag for the subject's new content where it edits ([`Counters::edited_as`]),
/// and the step's index on the line. Two branches whose steps share a tag move or edit alike.
#[derive(Clone, Copy, Debug)]
pub struct Names<'a> {
    pub moves: &'a str,
    pub edits: &'a str,
    pub index: usize,
}

impl<'a> Names<'a> {
    /// The names of step `index` of a line tagged `tag` for its moves and its edits alike.
    pub fn of(tag: &'a str, index: usize) -> Names<'a> {
        Names {
            moves: tag,
            edits: tag,
            index,
        }
    }
}

/// A case: its subject, where the subject stands on one line of history, and whether it is there.
#[derive(Clone, Debug)]
pub struct Case {
    pub id: usize,
    pub subject: Subject,
    pub present: bool,
    /// The subject's path where it stands, or where it last stood.
    pub path: String,
}

impl Case {
    /// The case's directory.
    pub fn root(id: usize) -> String {
        format!("c{id:05}")
    }

    /// A case whose subject starts at its first path, there where `present`.
    pub fn new(id: usize, subject: Subject, present: bool) -> Case {
        let root = Self::root(id);
        let path = match subject {
            Subject::File => format!("{root}/a/s.txt"),
            Subject::Directory => format!("{root}/a/d"),
        };
        Case {
            id,
            subject,
            present,
            path,
        }
    }

    /// The case's ID from its directory's name or a path below it: every digit after the `c`.
    pub fn id_of(path: &str) -> Option<usize> {
        let digits = path.split('/').next()?.strip_prefix('c')?;
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    }

    /// Adds the case's starting files to `tree` and the writes that make them to `ops`: the
    /// neighbor, the other directory's file, the filler the setup deletes, and the subject where
    /// it starts present.
    pub fn start(&self, tree: &mut Tree, counters: &mut Counters, ops: &mut Vec<Op>) {
        for path in [
            Self::neighbor(self.id),
            Self::other(self.id),
            Self::filler(self.id),
        ] {
            add(tree, counters, ops, path);
        }
        if self.present {
            self.add_subject(tree, counters, ops);
        }
    }

    /// The filler the setup deletes, leaving a free slot.
    pub fn filler(id: usize) -> String {
        format!("{}/f.txt", Self::root(id))
    }

    /// The neighbor no step changes.
    pub fn neighbor(id: usize) -> String {
        format!("{}/a/n.txt", Self::root(id))
    }

    /// The file of the case's other directory, which no step changes.
    pub fn other(id: usize) -> String {
        format!("{}/b/m.txt", Self::root(id))
    }

    /// The files of the subject at `path`.
    pub fn subject_files(&self, path: &str) -> Vec<String> {
        match self.subject {
            Subject::File => vec![path.to_string()],
            Subject::Directory => vec![format!("{path}/x.txt"), format!("{path}/y.txt")],
        }
    }

    /// Where the subject stands in `tree`, a tree its files may have moved in: its file's path,
    /// or the path of the directory holding its files. `None` where `tree` holds none of them.
    pub fn subject_in(&self, tree: &Tree) -> Option<String> {
        let root = Self::root(self.id);
        let others = [
            Self::neighbor(self.id),
            Self::other(self.id),
            Self::filler(self.id),
        ];
        let path = tree
            .below(&root)
            .map(|(path, _)| path)
            .find(|path| !others.contains(path))?;
        Some(match self.subject {
            Subject::File => path.clone(),
            Subject::Directory => path.rsplit_once('/')?.0.to_string(),
        })
    }

    /// Adds the subject at its path.
    fn add_subject(&self, tree: &mut Tree, counters: &mut Counters, ops: &mut Vec<Op>) {
        for path in self.subject_files(&self.path) {
            add(tree, counters, ops, path);
        }
    }

    /// The path a rename of the subject in its directory, in step `index` of the line tagged
    /// `tag`, takes it to.
    fn moved_within(&self, tag: &str, index: usize) -> String {
        let (directory, _) = self.path.rsplit_once('/').expect("A path in a directory");
        self.renamed_into(directory, tag, index)
    }

    /// The path a move of the subject to the case's other directory, in step `index` of the line
    /// tagged `tag`, takes it to.
    fn moved_across(&self, tag: &str, index: usize) -> String {
        let root = Self::root(self.id);
        let (directory, _) = self.path.rsplit_once('/').expect("A path in a directory");
        let other = if directory.ends_with("/a") {
            format!("{root}/b")
        } else {
            format!("{root}/a")
        };
        self.renamed_into(&other, tag, index)
    }

    /// The subject's path in `directory` under the name step `index` of the line tagged `tag`
    /// gives it.
    fn renamed_into(&self, directory: &str, tag: &str, index: usize) -> String {
        let (_, name) = self.path.rsplit_once('/').expect("A path in a directory");
        let stem = name.split(['_', '.']).next().unwrap_or(name);
        match self.subject {
            Subject::File => format!("{directory}/{stem}_{tag}{index}.txt"),
            Subject::Directory => format!("{directory}/{stem}_{tag}{index}"),
        }
    }

    /// Applies `step`, which names what it makes `names`, to the case and to `tree`, adding the
    /// working tree's changes to `ops` and the renumberings to `renumberings`, and answers what it
    /// armed. `parent` is the stored tree the step's commit is made on, which names the slots a
    /// deleted subject leaves.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        step: Step,
        names: Names<'_>,
        tree: &mut Tree,
        counters: &mut Counters,
        ops: &mut Vec<Op>,
        renumberings: &mut Vec<Renumbering>,
        parent: &Observed,
    ) -> Option<Armed> {
        let mut left = Vec::new();
        match step.action {
            Action::Keep => {}
            Action::Add => {
                self.add_subject(tree, counters, ops);
                self.present = true;
            }
            Action::Delete => {
                left = parent
                    .nodes
                    .range(self.path.clone()..)
                    .take_while(|(path, _)| path.starts_with(self.path.as_str()))
                    .filter(|(path, _)| {
                        let rest = &path[self.path.len()..];
                        rest.is_empty() || rest.starts_with('/')
                    })
                    .map(|(_, node)| node.id)
                    .collect();
                for path in self.subject_files(&self.path) {
                    tree.files.remove(&path);
                }
                ops.push(Op::Remove(self.path.clone()));
                self.present = false;
            }
            Action::Modify => self.edit(names, tree, counters, ops),
            Action::MoveWithin
            | Action::MoveAcross
            | Action::MoveModify
            | Action::DirtyMoveModify => {
                let to = if step.action == Action::MoveAcross {
                    self.moved_across(names.moves, names.index)
                } else {
                    self.moved_within(names.moves, names.index)
                };
                for (from, moved) in self
                    .subject_files(&self.path)
                    .into_iter()
                    .zip(self.subject_files(&to))
                {
                    let file = tree.files.remove(&from).expect("The subject's file");
                    tree.files.insert(moved, file);
                }
                ops.push(if step.action == Action::DirtyMoveModify {
                    Op::DirtyMove(self.path.clone(), to.clone())
                } else {
                    Op::Move(self.path.clone(), to.clone())
                });
                self.path = to;
                if step.action.edits() {
                    self.edit(names, tree, counters, ops);
                }
            }
        }
        self.arm(step, left, renumberings)
    }

    /// Arms the renumberings `step` asks of the subject where it stands, adding them to
    /// `renumberings`, and answers what it armed, where it armed a renumbering or deleted the
    /// subject. `left` holds the node IDs a deletion of the subject left, whose block the neighbor
    /// takes a slot of where the step reuses one.
    pub fn arm(
        &self,
        step: Step,
        left: Vec<NodeID>,
        renumberings: &mut Vec<Renumbering>,
    ) -> Option<Armed> {
        let at = renumberings.len();
        for &(node, block) in step.slot.renumberings() {
            let path = match node {
                Renumbers::Subject => self.path.clone(),
                Renumbers::FirstFile => self.subject_files(&self.path).remove(0),
            };
            renumberings.push(Renumbering {
                path,
                to: block.target(),
            });
        }
        let reuse_block = (step.reuse && !step.renumbers())
            .then(|| left.first().map(|&node| NodeBlock::index(node)))
            .flatten();
        if step.reuse {
            let to = if step.renumbers() {
                Some(RenumberTarget::BlockLeftBy(renumberings.len() - 1))
            } else {
                reuse_block.map(RenumberTarget::Block)
            };
            if let Some(to) = to {
                renumberings.push(Renumbering {
                    path: Self::neighbor(self.id),
                    to,
                });
            }
        }
        (renumberings.len() > at || !left.is_empty()).then_some(Armed {
            at,
            left,
            subject: self.subject,
            reuse_block,
        })
    }

    /// Edits the subject, an edit `names` names ([`Counters::edited_as`]): a file's content, or a
    /// directory's first file.
    fn edit(&self, names: Names<'_>, tree: &mut Tree, counters: &mut Counters, ops: &mut Vec<Op>) {
        let path = self.subject_files(&self.path).remove(0);
        let file = tree.files[&path];
        let edited = counters.edited_as(file, (names.edits, names.index));
        tree.files.insert(path.clone(), edited);
        ops.push(Op::Write(path, content(edited)));
    }
}

/// Adds a new file at `path` to `tree` and its write to `ops`.
pub fn add(tree: &mut Tree, counters: &mut Counters, ops: &mut Vec<Op>, path: String) {
    let file = counters.new_file();
    tree.files.insert(path.clone(), file);
    ops.push(Op::Write(path, content(file)));
}
