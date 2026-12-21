---
type: feature
---

- `lore-capi`: `lore_revision_sync` and its `_async` form, where the local and remote branches have
  diverged and the sync merges them, stop when their cancel token is cancelled while the merge
  reads the branch and its history and compares the two sides, and just before it applies the
  merge, as a merge started on its own does. A sync stopped there leaves the working tree, the
  staged changes and the latest revision of the branch as they were. Where files are marked dirty
  and nothing is staged, the merge first records those marks, and a sync stopped after that leaves
  the record, as a merge that fails there does. Once the merge starts to write the working tree,
  the sync runs to its end and reports its own status.
