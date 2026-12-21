---
type: fix
---

- `lore-revision`: Fixed cloning the tree of a linked or layered repository cutting off the file
  writes it had started when it could not read an entry of a directory. This affected
  `lore link add`, `lore layer add`, and a sync or branch switch that adds a link. Each write that
  started now finishes before the failure is reported.
