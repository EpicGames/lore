---
type: fix
---

- `lore-capi`: Fixed `lore_storage_upload` and `lore_storage_upload_async` reporting an item as
  uploaded when the remote did not take its content, such as an upload the remote refused or one
  still throttled when its retries ran out. The item reports `LORE_ERROR_CODE_INTERNAL`, the call
  fails, and the content stays held locally, not durable.
