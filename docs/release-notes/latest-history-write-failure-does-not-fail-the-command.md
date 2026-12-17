---
type: fix
---

- `lore-revision`: Fixed a command that moved a branch's local latest, such as a commit, push,
  reset, sync, restore or branch switch, being reported as failed when recording the branch's
  latest history then failed. The command succeeds and logs a warning, and
  `lore branch latest list` lacks that entry.
- `lore-capi`: Fixed `lore_revision_tree_commit` and `lore_revision_tree_commit_async` failing with
  `LORE_ERROR_CODE_INTERNAL` and putting the handle back on its parent revision when recording the
  branch's latest history failed after the branch latest moved, which made every later commit on
  the handle fail. It reports the new revision, and the next commit on the handle succeeds.
