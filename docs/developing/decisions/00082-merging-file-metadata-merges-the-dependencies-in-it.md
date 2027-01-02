---
status: accepted
date: 2026-12-29
---

# ADR-00082: Merging file metadata merges the dependencies in it

## Context and Problem Statement

A file dependency is an entry in the custom metadata of both its files, and each entry names the
other file by its node ID in the tree that holds the list. Merging copied the custom metadata of
each file the merged branch changed as that branch held it. Two trees of one repository can hold one
file on different nodes, so a copied entry could name an unrelated file. The copy also replaced
the current branch's list, and left the file at the dependency's other end without the entry.

What does an operation that brings a file's custom metadata from one tree into another do with the
dependencies in it?

## Decision Drivers

- A dependency names the same two files after merging as before, and both list it.
- What either branch did to a file's dependencies survives.
- The stored format stays as it is, so clients and servers of different versions read one another's
  revisions.
- Merging files without custom metadata costs nothing beyond the read that finds that out.

## Considered Options

- Merge the dependencies: apply what the merged branch changed since the base revision to the
  current branch's lists.
- Take the merged branch's lists, with each entry's node ID translated.
- Store the other file's file ID in each entry in place of its node ID.

## Decision Outcome

Chosen option: "Merge the dependencies", because it alone keeps what both branches did without
changing the stored format.

Every operation that copies file metadata from one tree to another merges the dependencies in it,
through `dependency::merge`, with the base revision: merging into and from a branch, a sync of
divergent history, a cherry-pick, a revert, a restore and the server's fast-forward merge. A new
operation that copies file metadata does the same.

It merges them once the merged tree holds each file once, on the node its revision holds it on.
Without a conflict, that is as soon as every change is staged. With one, it is in the commit, once
the last conflict is resolved: until then the staged tree keeps the current branch's dependencies,
and its metadata names the revisions merged.

It merges a dependency by these rules:

- What either branch added since the base revision stays, and what either removed goes. A
  dependency's tags are merged the same way.
- A dependency one branch removed and the other changed the tags of stays.
- A dependency of a file the merged branch changed goes where the merged tree doesn't hold its other
  file, whichever branch added it.
- Dependencies never cause a conflict. They're merged for a file in conflict too, whichever side its
  content is taken from.

A file is matched across trees by its file ID, never by its node ID alone: at its node ID, then at
its path, then in a comparison of the two whole trees, which is made only for a file with custom
metadata. A directory and a link have no file ID. A directory is matched by its path, node ID or
files, unless each branch added one, and a link by its path, node ID or the repository it mounts.

A server bounds the memory it merges in, since a client decides how many files and how long lists a
push has. It declines a push past those bounds, and the client then syncs, which merges it without
them.

### Consequences

- Good, because a dependency between files names the same two after merging, in the lists of both.
- Good, because the stored format doesn't change.
- Neutral, because merging a file with dependencies reads the base revision's lists, and loads and
  stores the metadata of the file at each changed dependency's other end.
- Bad, because merging needs the custom metadata of each file it changes, and of each file a changed
  dependency names, which copying didn't. An offline client that lacks some of it fails to merge.
- Bad, because a dependency added between two files whose content the merged branch didn't change
  isn't brought: the difference between two revisions names no change of metadata alone.
- Bad, because nothing identifies a directory as a file ID does a file, so a dependency on one can
  still go wrong where the branches move or replace directories.

## Pros and Cons of the Options

### Merge the dependencies

- Good, because dependencies added on both branches survive, whichever branch edited the files.
- Bad, because it needs the base revision's lists.

### Take the merged branch's lists, with each entry's node ID translated

- Good, because it reads nothing of the base revision.
- Bad, because the dependencies the current branch added since are lost, and one it removed comes
  back.

### Store the other file's file ID in each entry in place of its node ID

- Good, because an entry then names the same file in every tree.
- Bad, because clients that don't read the new format lose the dependencies, and every stored list
  needs a migration.
- Bad, because finding a file by its file ID takes a search of the tree, on each read of a list.

## More Information

The tests are in `lore-revision/tests/unit/revision/merge_dependencies.rs`. They run the rules for
files without a conflict through a merge, a cherry-pick, a sync of divergent history and the
server's fast-forward merge, and those for a conflict through each way of resolving it.
