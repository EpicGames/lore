---
type: improvement
---

- `lore-revision`: `lore clone --vfs swfs --prefetch <file>` fetches the files and directories an
  access recording names into the instance's store in the background, as a FUSE clone does. An
  SWFS clone ignored the option before. Every SWFS clone also loads the revision's tree, but no
  file content, in the background, as a FUSE clone does; `LORE_TREE_PREFETCH_DEPTH` sets how much
  of it, and `0` turns it off. The clone returns before either finishes, a sync to another
  revision stops them, and unmounting the instance cancels them.
