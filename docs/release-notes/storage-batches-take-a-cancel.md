---
type: feature
---

- `lore-capi`: The storage calls that take a batch of items stop when their cancel token is
  cancelled while they run in the calling process: `lore_storage_put`, `lore_storage_put_resolved`,
  `lore_storage_put_file`, `lore_storage_put_file_resolved`, `lore_storage_get`,
  `lore_storage_get_resolved`, `lore_storage_get_file`, `lore_storage_get_file_resolved`,
  `lore_storage_get_metadata`, `lore_storage_copy`, `lore_storage_upload`,
  `lore_storage_obliterate`, `lore_storage_mutable_store`, `lore_storage_mutable_compare_and_swap`,
  `lore_storage_mutable_load` and `lore_storage_mutable_list`, and their `_async` forms. A cancelled
  call starts no more items, waits for the items it started, which run to their end and report their
  own results, reports each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its item
  event, and completes with `LORE_ERROR_CODE_CANCELLED`. A call that had started every item reports
  its own status, and `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
  `lore_storage_copy` also stops before it has the remote authorize the next source partition. While
  any item of `lore_storage_obliterate` waits for the remote, the call takes no cancel, so the items
  that start meanwhile also run to their end. The caller's cancel does not stop a call once it is
  relayed to the service process. A call whose cancel token is already cancelled when it starts completes with
  `LORE_ERROR_CODE_CANCELLED` and reports no item.
