---
type: fix
---

- `lore-revision`: Fixed `lore push` leaving a revision committed through a link that names a branch
  other than the parent's on no branch of the linked repository. The push now moves that branch
  onto it. A revision an earlier client committed this way stays on no branch.
