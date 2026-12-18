---
type: fix
---

- `lore-server`: Fixed some pushes being accepted that add a file whose metadata the server does
  not hold. The server refuses such a push.
- `lore-client`: Fixed `lore push` leaving the file metadata of some added files unsent.
