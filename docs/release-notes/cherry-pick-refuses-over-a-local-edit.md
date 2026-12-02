---
type: fix
---

- `lore-revision`: Fixed `lore revision cherry-pick` writing over or deleting a local edit of a file
  the picked revision changes or deletes. The cherry-pick now refuses with `LocalModifications`
  before writing anything, as `lore branch merge` and `lore revision revert` do.
