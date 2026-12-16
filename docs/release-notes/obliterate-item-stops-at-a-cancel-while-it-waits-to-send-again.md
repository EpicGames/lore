---
type: improvement
---

- `lore-capi`: `lore_storage_obliterate` and `lore_storage_obliterate_async` stop an item that
  waits to send its request to the remote again after the remote asked it to slow down, when the
  call's cancel token is cancelled while the call runs in the calling process, and report that item
  with `LORE_ERROR_CODE_CANCELLED`. The call took no cancel while any of its items waited for the
  remote before. The item's obliterate in the local store runs to its end, and a reconnect to the
  remote runs to its end.
