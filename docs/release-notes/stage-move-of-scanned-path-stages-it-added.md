---
type: fix
---

- `lore`: Fixed `lore stage move` of a path that a `lore status --scan` listed as untracked staging
  a move from the empty path `/`. The moved path is now staged as added at its destination.
