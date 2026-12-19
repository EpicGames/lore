---
type: feature
---

- `lore-capi`: `lore_branch_merge_start`, `lore_branch_merge_restart`, `lore_revision_cherry_pick`,
  `lore_revision_revert`, `lore_revision_revert_restart` and `lore_file_stage_merge`, and the
  abort, resolve (with `_mine` and `_theirs`) and unresolve calls of a merge and of a revert, with
  their `_async` forms, stop when their cancel token is cancelled while they run in the calling
  process on an instance that is not virtual, and complete with `LORE_ERROR_CODE_CANCELLED`. They
  stop while they wait to open the instance, while they read what they merge, compare or resolve,
  and just before they first write to the working tree or the staged changes, so a stopped call
  leaves the working tree, the staged changes and any merge in progress as they were. Where files
  are marked dirty and nothing is staged, a merge, cherry-pick or revert first records those marks
  for its commit; a call stopped after that leaves the record, as a call that fails there does, and
  only a commit with the same parents uses it to mark those files dirty again. Once a call has
  started to write the working tree or the staged changes, it runs to its end and reports its own
  status, its commit included.
