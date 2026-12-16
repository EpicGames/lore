---
type: fix
---

- `lore-base`: Fixed the `BranchAlreadyExists` (57) message suggesting `lore branch switch` for
  commands where that advice is wrong, such as `lore branch push`, `lore branch create --force` and
  a sync. The message now reads `Branch <branch> already exists`. The exit status is unchanged:
  scripts that match the message text should match exit status 57 instead.
