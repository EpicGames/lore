---
type: fix
---

- `lore-revision`: Fixed `lore commit` through a link failing with exit code 41 after a sync
  brought in a pin that another instance pushed through the link. The commit now succeeds without
  `--force` or a fresh clone. A commit through a link that is still refused names the mount, its
  pin and this instance's latest revision of the linked branch, and suggests unstaging, then
  `lore link update <mount> --pin <latest>`, followed by
  `lore branch merge start <branch> --link <mount>` where the two have split, instead of a sync.
