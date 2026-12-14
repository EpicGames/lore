---
type: fix
---

- `lore-revision`: Fixed `lore link update --pin` with a revision of another repository emptying
  every mount of the linked repository. `lore link update` and `lore link add` now refuse a pin
  that is not a revision of the linked repository with `RevisionNotFound` (88) before they change
  anything. To restore a mount the earlier behaviour emptied, run `lore unstage <mount>` if a
  `lore stage --scan` staged its deletes, then `lore reset <mount>`, which also discards edits
  staged inside the link.
