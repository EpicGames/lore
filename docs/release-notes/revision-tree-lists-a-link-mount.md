---
type: fix
---

- `lore-server`: Fixed `RevisionTree` answering `INVALID_ARGUMENT` for a path prefix that names a
  link mount. It lists the mounted tree, as it does for a path below the mount. A prefix at or
  below a mount the caller can't read, or whose linked revision isn't on the server, answers
  `NOT_FOUND`, as a missing path does; below a mount whose linked revision isn't on the server it
  answered `INTERNAL` before. A prefix below links lists linked trees only as deep as the walk
  from the root does, 8 links in all, its path included: a prefix through more than 8 links
  answers `NOT_FOUND`, where it listed the tree before, and one below fewer lists fewer nested
  links than before.
