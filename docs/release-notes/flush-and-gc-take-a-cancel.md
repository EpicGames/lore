---
type: feature
---

- `lore-capi`: `lore_storage_flush` and `lore_storage_flush_async` stop soon after their cancel
  token is cancelled while they run in the calling process, and complete with
  `LORE_ERROR_CODE_CANCELLED`. The writes they did not flush stay pending for a later flush or the
  handle's close, and the stores stay usable.
- `lore-capi`: `lore_repository_flush` and `lore_repository_flush_async` stop waiting for the
  library's outstanding tasks when their cancel token is cancelled, and complete with
  `LORE_ERROR_CODE_CANCELLED`. The tasks run to their end, and a later `lore_repository_flush` and
  `lore_shutdown` wait for them.
- `lore-capi`: `lore_repository_gc` and `lore_repository_gc_async` stop soon after their cancel
  token is cancelled while they run in the calling process, including while they wait for another
  call or for a collection already running, and complete with `LORE_ERROR_CODE_CANCELLED`. What
  the collection reclaimed before the cancel stays reclaimed, the store stays usable, and a later
  `lore_repository_gc` finishes the work. A collection that ends or fails as the cancel arrives
  completes as it does without the cancel, and the collection the library runs by itself is not
  stopped.
- `lore-capi`: Each of these calls, relayed to the service process, runs to its end once relayed.
