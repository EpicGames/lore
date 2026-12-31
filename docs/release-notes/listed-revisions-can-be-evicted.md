---
type: improvement
---

- `lore-revision`: A local store at its size limit can evict the revisions it read from the server's
  revision lists, as it can other content the server holds. It used to keep them. Reading such a
  list does less work, and each revision it stores takes slightly more disk space.
