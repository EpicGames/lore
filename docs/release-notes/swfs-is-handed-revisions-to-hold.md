---
type: improvement
---

- `lore-revision`: An SWFS operation can be handed a revision to hold, as a FUSE operation is. It
  describes the paths the revision changes to the mount when the operation ends and writes none
  of them through the mount, and it refuses to replace a local change by the rules a FUSE
  instance follows, naming each path it refuses before it changes anything. `lore clone --vfs swfs`
  and `lore sync` on an SWFS instance hand it their revisions this way.
