---
type: fix
---

- `lore`: Fixed `revision::commit_with_metadata` panicking on metadata arrays of different
  lengths and failing with an internal error on a value its format cannot hold. Both now fail
  with invalid arguments.
