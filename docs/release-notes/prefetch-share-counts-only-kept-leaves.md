---
type: fix
---

- `lore-revision`: Fixed sequential prefetch of FUSE reads sometimes prefetching less than it may
  hold while several files were read at once, which set another file's prefetch back to its
  smallest read-ahead.
