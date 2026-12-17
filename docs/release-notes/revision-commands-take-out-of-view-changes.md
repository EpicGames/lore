---
type: fix
---

- `lore-revision`: Fixed `lore revision cherry-pick` and `lore revision revert` under a view leaving
  changes at paths the view excludes out of the revision they make, with nothing reported. Where
  nothing conflicts at such a path, they now make the same revision as without the view, and write
  nothing the view excludes. A file moved from such a path into the view is written from the
  revision rather than taken from that path. A conflict at a path the view excludes takes the incoming side
  without asking, as `lore branch merge` does, so a revert can discard the branch's own later edit
  of a file the view excludes.
- `lore-revision`: Fixed `lore branch merge into` under a view leaving the current branch's changes
  at paths the view excludes out of the target branch, and losing from the target branch a file
  moved into such a path. The target branch now takes them, moves into and out of such a path
  included.
- `lore-revision`: Fixed `lore branch merge` under a view skipping a link whose incoming changes
  are all at paths the view excludes, so the link's pin wasn't moved. The merge now merges the
  link.
- `lore-revision`: Fixed `lore branch merge` under a view writing a file or directory moved into a
  path the view excludes to that path in the working tree. The merge now removes it from the
  working tree, keeping a directory that holds files the tree doesn't track, and writes nothing
  the view excludes.
