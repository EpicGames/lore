---
type: feature
---

- `lore-capi`: `lore_repository_status` with `scan`, `check_dirty` or `reset`, `lore_file_stage`,
  `lore_file_stage_move`, `lore_file_unstage`, `lore_file_dirty`, `lore_file_dirty_move` and
  `lore_file_dirty_copy`, and their `_async` forms, stop when their cancel token is cancelled while
  they run in the calling process on an instance that is not virtual, and complete with
  `LORE_ERROR_CODE_CANCELLED`. They stop while they wait to open the instance, between two paths,
  layers or directories they walk, between two directories of the working tree a status with `scan`
  reads, and before they store what they found. A stopped call stores none of the staged changes or
  dirty marks it found, so the instance keeps the ones it had, but for the layers whose marks
  `lore_file_dirty` stored before it stopped and, for `lore_file_unstage` stopped at a layer, what
  it stored for the instance and the layers before it. A status with `reset` stopped once it dropped
  the instance's staged changes leaves nothing staged or marked in the instance, while its layers
  keep theirs, and a later status with `scan` finds the changed files again. An unstage takes no
  cancel from just before it puts back a staged link change at its mount, or from the end of its
  walk where it puts back none, until it has stored the staged changes of the instance or layer it
  is unstaging, and can still stop at a layer it unstages after that one. Once any other call has
  started to store the staged changes or marks it found for the instance, it runs to its end and
  reports its own status.
