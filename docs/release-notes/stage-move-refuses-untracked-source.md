---
type: fix
---

- `lore`: Fixed `lore stage move` accepting a source path that a `lore status --scan` listed as
  untracked and staging a move from the empty path. The move is now refused with
  `NodeNotFound` ("Node not found"), as it already was where no scan had listed the path.
