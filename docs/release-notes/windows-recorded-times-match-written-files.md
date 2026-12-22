---
type: fix
---

- `lore-revision`: Fixed the first `lore status --scan` after cloning, adding a link or a layer,
  or syncing to a revision that adds a link hashing files the command had just written, on a
  Windows working tree on ReFS, Dev Drive included. The scan now finds those files unchanged
  without reading them.
