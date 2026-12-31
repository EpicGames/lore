---
status: accepted
date: 2026-12-31
---

# ADR-00080: A revision records the first parent's history of what it leaves unchanged

## Context and Problem Statement

A revision records two history entries for each file and directory: its last change on the line of the first parent, and its last change on the line of the second. `lore file history` follows the first entry, or the second where the first is empty. The caught-up check follows both.

Most revisions are built on their first parent, so their tree already holds the first parent's history. Two kinds aren't. When a sync merges a diverged branch, the remote latest is the first parent, but the tree is built from the local latest. When a forced commit takes changes staged on one revision onto a later one, the later revision is the first parent.

Such a revision took the first parent's history only for the files merging changed, and for the files of the first parent's own changes. Every other file kept the history of the revision the tree was built from. Where two users merged the same branch and the second synced, both sides held the branch's edit, so merging changed nothing in the file, and its history led to the revision from before the edit.

The entries are part of an immutable revision, so a wrong one stays wrong. What history does a revision record for a file it leaves as its first parent holds it, when its tree was built on another revision?

## Decision Drivers

- The history of a file leads to the revision that gave the file its content.
- A file's history on a branch doesn't change because of a merge that leaves the file alone.
- A commit, an ordinary merge, and a sync that merges nothing do no extra work.
- The format of stored data stays as it is.

## Considered Options

- Take the first parent's history, and find the files by comparing the two trees' blocks.
- Take the first parent's history, only for files the local latest itself changed.
- Keep the local line's history, and add the local latest to it.
- Walk the remote line's revisions since the two lines split, and collect the files they changed.

## Decision Outcome

Chosen option: "Take the first parent's history, and find the files by comparing the two trees' blocks", because it's right for every file and its cost doesn't grow with the number of revisions.

A merge whose tree was built on its second parent records, for each file and directory:

- **Changed by the first parent itself:** a first entry that names the first parent, as in any revision built on it.
- **Changed by merging:** the first parent's first entry. For a file merging added, which the second parent lacks, both of the first parent's entries.
- **Changed only on the local line:** the local line's first entry. The file's history lists the merge first. A directory in which both lines changed files, and merging added or moved none, counts as changed there only.
- **Left as the first parent holds it:** both of the first parent's entries. Where the first parent has no second entry, the tree keeps its own.

The second entry comes from the second parent, as in any merge, where merging changed the file or the second parent itself did. Otherwise a file the first parent itself changed has none.

A revision with one parent, whose tree was built on another revision, records that parent's history for everything the parent holds: both entries, and no second entry where the parent has none.

A tree stores its nodes, and their history, in blocks of 512, and lists the blocks by address. Two blocks at the same address hold the same content, so only the blocks at different addresses are compared, several at a time. Those the local store lacks are fetched together, while the merge compares the two lines. Most nodes have one ID in both trees. A file is the same in both where its file ID is, and a directory where its path is. Where no directory has one ID in both trees and another name or parent, one ID, name and parent mean one path, and no other block is read. Any other node is looked for in the first parent: a file by its file ID where the revision moved it, and otherwise at its path, from its directory's counterpart. That can read blocks both trees share. The tree's history doesn't hold what its second parent changed itself, so where a directory was renamed, the nodes that revision moved are looked for too, by its own list of changes. A merge left staged, by conflicts or by `--no-commit`, records nothing yet, but does this once when it's staged, so that the local store holds what an offline commit of it reads.

### Consequences

- Good, because a file's history on a branch reads the same before and after a sync that leaves the file alone.
- Good, because a sync that brings in many files reads a history block of the remote latest at most twice, where it read one for each file.
- Neutral, because a local edit that was undone before the sync isn't listed by `lore file history` after it. A branch merge doesn't list one either.
- Bad, because a merging sync fetches the blocks that differ even when no file in them needs a new entry, or when it's left staged.
- Bad, because a forced commit that moves staged changes onto a later revision compares the two trees too. Offline, it fails where the local store lacks a block it reads, as any offline commit after a sync can.
- Bad, because an offline commit of a merge left staged can still fail after another change is staged beside it: one that adds a file, as any offline commit can, or, in an instance with a view where a directory was renamed, one in a block both trees held alike. The other directories of that block are then looked up by path, through blocks the view left out.
- Bad, because the history of a file the merge changes against the remote can still leave out a remote edit that was undone, or that the merge base holds too.
- Bad, because revisions already pushed keep the entries they have.

## Pros and Cons of the Options

### Take the first parent's history, by comparing blocks

- Good, because it covers a change both sides merged, one a side made and undid, and staged changes moved onto another revision, whatever the length of the remote line.
- Bad, because it reads both trees' version of each differing block.

### Take the first parent's history, only for files the local latest changed

- Good, because the local latest's list of changes is already in memory.
- Bad, because an edit the remote line made and undid drops out of the file's history.

### Keep the local line's history, and add the local latest

- Good, because it reads nothing more.
- Bad, because the file's history on the branch changes: the revision that brought the edit to the branch gives way to one from the local line. The caught-up check can then miss the revision the file's chain latest names.

### Walk the remote line's revisions

- Good, because it finds exactly the files the remote line changed.
- Bad, because it reads each revision's state, tree and changes: about 3,000 reads for a line of 1,000 revisions.

## More Information

- [ADR-00021](00021-view-independent-merges-and-subtree-grafting.md) covers which changes a merge takes. This record covers the history the merge writes for them.
- The rules are implemented in `lore-revision/src/commit.rs`, and `lore-revision/src/revision/last_modified.rs` documents the entries.
