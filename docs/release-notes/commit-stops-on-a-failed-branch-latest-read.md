---
type: fix
---

- `lore-revision`: Fixed `lore commit`, also with `--layer` or `--link`, and `lore revision amend`
  carrying on as if the branch had no latest revision when they couldn't read it. They then
  reported that the branch had advanced, or committed without checking whether another instance
  had advanced it. They now stop with that read's error. They also read that latest revision from
  the instance's own record, without asking the remote.
