---
type: fix
---

- `lore-revision`: Fixed `lore dirty copy` onto a path its directory holds, in the same spelling
  or one differing only in case, adding a second entry of that name to the staged tree. The copy
  fails with an invalid-argument error and marks nothing. A destination held only as deleted is
  copied onto.
