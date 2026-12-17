---
status: accepted
date: 2026-12-16
deciders: Raghav Narula
---

# ADR-00064: Cherry-pick, revert and merge into diff over the full tree under a view

## Context and Problem Statement

[ADR-00021](00021-view-independent-merges-and-subtree-grafting.md) decided that a view gates the
work that reaches disk and never the work on the tree, and made `lore branch merge` diff over the
full tree. Other commands that built a set of changes still diffed through the instance's view.
Under a view, `lore revision cherry-pick` and `lore revision revert` left changes at paths the view
excluded out of the revision they made. `lore branch merge into` left the current branch's
out-of-view changes out of the target branch, and lost a file moved into an excluded path. Before
it merged a link, a branch merge checked whether the link held content divergence, and that check
diffed through the view too: it skipped a link whose incoming changes were all out of view, so the
link's pin didn't move. None of these commands reported anything.

The question was whether the rule ADR-00021 set for branch merge held for every command that diffed
revisions to make a new one, and what cherry-pick or revert did with a conflict at a path the view
excluded.

## Decision Drivers

- A command makes the same revision under a view as with no view.
- A sparse working tree stays sparse: a command writes nothing the view excludes to disk.
- A conflict at a path the view excludes has no file on disk to resolve in.
- Commands that apply a diff through the realization of a merge treat a conflict the same way.

## Considered Options

A conflict at an out-of-view path in cherry-pick or revert:

- Refuse the command
- Leave the conflict unresolved
- Take the incoming side, as branch merge does

## Decision Outcome

**Cherry-pick, revert, merge into and the link content-divergence check of a branch merge diff over
the full tree, and the view decides only what the working tree gets.** This follows from ADR-00021.
We weighed no other scope. Each takes its context with no view from
`RepositoryContext::to_full_tree_context`, which branch merge uses too:

- `lore revision cherry-pick` and `lore revision revert` diff with `revision::diff3_collect` on that
  context, and apply the diff through `branch::merge::apply_diff`, which realizes it on the
  instance's context. Realization stages out-of-view nodes and writes none of them to disk. Neither
  command adopts an out-of-view subtree whole: adoption only saves work, and adds risk. A move to an
  excluded path removes its visible source, and a move from an excluded path writes its
  destination from the node, leaving whatever stands at the source. The check of the working tree
  for local modifications that comes before realization still reads every path a change touches,
  the view notwithstanding.
- `lore branch merge into` diffs the target branch's latest state against the current state on that
  context. It already realizes as a merge and writes nothing to disk, so the commit takes an
  out-of-view file's content from the staged node.
- `link_has_content_divergence` diffs the linked revisions on that context, so a branch merge merges
  a link whose incoming changes are all out of view.

Chosen option for a conflict: "Take the incoming side, as branch merge does," because cherry-pick
and revert already apply their diff through the realization of a merge. Realization takes the
incoming side of an out-of-view conflict and flags the node `StagedMergeTheirs`, except at a link
mount, where taking a side would add or remove a link without asking, so the conflict stays. It
keeps one rule for every command that applies a diff, and needs no file on disk.

### Consequences

- Good, because cherry-pick, revert and merge into make the same revision under a view as with no
  view where nothing conflicts out of view, and a branch merge moves a link's pin whatever the view.
- Good, because an out-of-view path reaches the revision and stays off disk.
- Bad, because an out-of-view conflict in cherry-pick or revert takes the incoming side without
  asking. A revert under a view can discard the branch's own later edit of an out-of-view file,
  where with no view it reports a conflict.
- Bad, because a file the tree doesn't track at a path the view excludes, where an incoming change
  adds, changes or moves a file, refuses the command with local modifications, though
  realization wouldn't write there. Checking only the ends realization writes was tried and
  dropped: a check that skips a path can skip one it should read, and then realization
  overwrites local work, where a check that reads too much only refuses.
- Bad, because `lore revision restore` doesn't follow the rule yet. Under a view it still leaves
  out-of-view changes out of the revision it makes.

## Pros and Cons of the Options

### Refuse the command

- Good, because the command discards nothing without asking.
- Bad, because the user has to widen the view to finish the command, and branch merge doesn't ask
  for that.

### Leave the conflict unresolved

- Bad, because the `~mine`, `~theirs` and `~base` copies have no file to sit beside, and nobody can
  edit a merge result that isn't on disk. `merge resolve theirs` does nothing at an out-of-view
  path (ADR-00021), so the user couldn't resolve the conflict.

### Take the incoming side, as branch merge does

- Good, because the command finishes, and the node's flags record the choice.
- Bad, because it can discard a later edit without asking, as the consequences say.

## More Information

[ADR-00021](00021-view-independent-merges-and-subtree-grafting.md) set the rule for branch merge.
This ADR extends that rule to more commands and doesn't replace it, so ADR-00021 stays accepted.

`scripts/test/test_revert.py` `test_revert_conflict_resolution` shows the case with no view: a
revert of a revision whose file the branch edited again reports a conflict.

This decision leaves out `lore revision restore`, because diffing over the full tree isn't enough
for it. A commit reads a staged file from the working tree, with two exceptions at a path the view
excludes. It takes the content of a file a merge staged from the staged node (`takes_staged_content`
and `merged_past_the_view` in `lore-revision/src/commit.rs`). It also keeps the committed content of
a file whose only staged change is its `unmergeable` decision (`keeps_committed_content`). A file
whose content restore changes matches neither exception. The commit reads such a file from the
working tree, which holds no file at an out-of-view path or a stale one, and records it as deleted
or with stale content. A fix needs restore to stage with the merge flags, which marks every restored
file as merged in the revision's delta and history, or a change to that commit rule.
`scripts/test/test_merge_view.py` `test_restore_takes_changes_out_of_view` records the gap as a
strict expected failure.
