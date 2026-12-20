---
type: feature
---

- `lore-capi`: `lore_file_reset`, `lore_file_reset_to_last_merged` and `lore_file_write`, and their
  `_async` forms, stop when their cancel token is cancelled while they run in the calling process
  on an instance that is not virtual, and complete with `LORE_ERROR_CODE_CANCELLED`. A reset stops
  while it waits to open the instance, while it resolves the revision it resets to and reads the
  staged changes below the paths, between two paths, directory entries or files it resets, between
  two fragments of a file it writes, and before it stores what it changed. A stopped reset stores
  none of the staged changes or dirty marks it cleared, so the instance keeps the ones it had,
  while the working tree can be part reset; a file whose write it stopped keeps what it held, or,
  with direct write, is left part written. A staged link change a reset has started to put back,
  a directory it has started to remove, such as an untracked one a purge removes, and a reset that
  has started to store what it changed, run to their end. A stopped write leaves its destination as it was, but
  with direct write, which leaves a file of several fragments part written.
