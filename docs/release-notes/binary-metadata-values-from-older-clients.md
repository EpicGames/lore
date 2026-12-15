---
type: breaking
---

- `lore-server`: Setting a binary branch or repository metadata value from a large file with a
  client from an earlier release fails with `NOT_FOUND`, unless the server already stores every
  part of that file's content. A client from an earlier release uploads only the part of the
  value that names the rest, and the server refuses a value it does not hold whole. Update the
  client to set such a value.
