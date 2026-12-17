---
type: improvement
---

- `lore-capi`: `lore_revision_tree_commit` and `lore_revision_tree_commit_async` with
  `remote_write` no longer upload the copy of the staged tree they keep for restoring the handle,
  which no revision refers to.
