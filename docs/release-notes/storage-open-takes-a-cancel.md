---
type: feature
---

- `lore-capi`: `lore_storage_open` and `lore_storage_open_async` stop when their cancel token is
  cancelled while they run in the calling process: before they open the stores of an instance, and
  while they wait for another call or process to let go of one of them as they open or claim them.
  A cancelled open completes with `LORE_ERROR_CODE_CANCELLED`, delivers no
  `LORE_EVENT_STORAGE_OPENED` and keeps no claim on the stores: it opens a handle or none. The
  upgrade of an immutable store an earlier release created runs to its end once it starts, and once
  the call has claimed both stores it runs to its end. A call relayed to the service process runs
  to its end once relayed.
