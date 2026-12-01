---
type: improvement
---

- `lore-revision`: An SWFS instance fetches a directory's small files when the first of them is read, several at
  once, so that reading through a directory waits on the remote fewer times.
- `lore-revision`: A read or directory listing on an SWFS instance that waits on the remote no longer holds up
  other reads, listings and writes on the same instance.
