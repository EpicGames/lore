---
type: feature
---

- `lore-capi`: `lore_revision_diff_args_t` gains `no_view`. With it set, a revision diff also lists the changes to
  paths the view excludes, and with `file_diff` sends their patches. What the instance does not hold of them is read
  from the remote, so such a diff can fail offline. A zeroed struct diffs through the view, as before.
- `lore-client`: `lore revision diff --no-view` does the same.
