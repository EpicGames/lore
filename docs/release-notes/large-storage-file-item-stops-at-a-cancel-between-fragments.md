---
type: improvement
---

- `lore-capi`: `lore_storage_put_file`, `lore_storage_put_file_resolved`, `lore_storage_get_file`
  and `lore_storage_get_file_resolved`, and their `_async` forms, stop an item of more than one
  fragment before its next fragment when the call's cancel token is cancelled while the call runs
  in the calling process, and report it with `LORE_ERROR_CODE_CANCELLED`. A started item ran to its
  end before. A stopped put keeps the fragments it stored, stores no address, and leaves its key as
  it was. A stopped get leaves its path untouched and keeps its temporary file only for a range of
  at least 32 MiB, as a failed get does. A call that stopped no item reports its own status, and
  `LORE_EVENT_STORAGE_PUT_STATS` counts each item it stopped as failed.
