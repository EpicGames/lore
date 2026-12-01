---
type: fix
---

- `lore-server`: Fixed a push with `fast_forward_merge` of a revision several revisions ahead of the
  branch's latest, or ending in a merge, keeping only the changes of its last revision. The earlier
  revisions' files must now have been uploaded too, and a push is refused where the server finds no
  base revision to merge from.
