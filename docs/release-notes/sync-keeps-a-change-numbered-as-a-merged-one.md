---
type: fix
---

- `lore-revision`: Fixed a sync or merge silently dropping a committed change to a file. When two
  clones of a branch had each committed the file on the same revision and one of the commits was
  already merged, the other could be taken as merged too, because both have the same revision
  number, and the file was left with the remote content. The change now merges, or is reported as
  a conflict.
