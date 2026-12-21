---
type: feature
---

- `lore-capi`: `lore_revision_sync` and `lore_branch_switch`, and their `_async` forms, stop when
  their cancel token is cancelled while they run in the calling process on an instance that is not
  virtual, and complete with `LORE_ERROR_CODE_CANCELLED`. They stop while they wait to open the
  instance, while they read the remote and walk the history to choose the revision, before a
  switch creates locally a branch only the remote holds, before they report the revision they
  carry the working tree to, while a sync walks the dependencies of the root files it names, and
  between two files of the working tree they check, delete or write. The files they were writing
  are finished first, but for a file of several fragments, which keeps its earlier content, or
  with direct write is left part written.
  A stopped call leaves the instance's current revision, its staged changes, its view and the
  latest revision of each branch as they were, but for each local branch a switch made of a branch
  only the remote held, and the working tree between the two revisions, so a status with scan
  reports the files it changed. Past the last point where it stops, which follows its last file, a
  call runs to its end, records the result and reports its own status. Where the local and remote
  branches have diverged, a sync that merges them stops only before the merge starts to write the
  working tree.
