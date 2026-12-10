---
type: improvement
---

- `lore-revision`: `lore stage`, `lore status` and the other commands that cross into a linked or
  layered repository connect to the remote for it only when they first need it, so staging files
  inside a link no longer waits for a connection the stage never uses.
