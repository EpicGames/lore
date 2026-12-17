---
type: fix
---

- `lore-revision`: Fixed `lore branch merge` and `lore_branch_merge_start` reporting an internal
  error where the branch to merge has revisions that aren't pushed and the remote branch has new
  ones, so neither the local nor the remote latest holds the other. The merge fails with "Branch
  history is divergent", exit status 42 and `LORE_ERROR_CODE_DIVERGENT`. Sync that branch, then
  merge again. Where a revision of the remote branch's history can't be read, the merge reports
  that read's error.
