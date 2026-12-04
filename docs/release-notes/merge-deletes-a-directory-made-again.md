---
type: fix
---

- `lore-revision`: Fixed `lore branch merge`, `lore revision cherry-pick` and `lore revision revert`
  failing because a directory they delete is not empty, and leaving the working tree partly
  merged, where the incoming change deletes a directory after moving a file out of it that the
  current branch edits, and the current branch deleted that directory and made it again since.
