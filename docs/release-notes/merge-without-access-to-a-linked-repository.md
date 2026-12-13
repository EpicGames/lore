---
type: fix
---

- `lore-revision`: Fixed `lore branch merge start`, by a user a linked repository refuses, failing
  with `Not authorized` or `Not authenticated` after staging, or leaving a link conflict that
  `resolve mine` settled by dropping a branch's linked changes. A link only the merged branch
  changed now takes its pin, and a link it adds lands at its pin. Where both branches changed a link
  to the repository, one removed it and the other moved it, this branch holds a mount of it the
  merged branch moves away from, or a folder on one branch is a link to it on the other, the merge
  is refused with `Not authorized` before anything is staged, without naming the link. A folder
  against a link used to conflict at the mount.
