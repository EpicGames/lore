---
type: feature
---

- `lore-capi`: `lore_revision_info` and `lore_revision_info_async` stop when their cancel token is
  cancelled while they run in the calling process: while they wait for another call or process to
  let go of the instance or of one of its stores, while they resolve a revision or a branch's
  latest, or before the next change they report, and complete with `LORE_ERROR_CODE_CANCELLED`.
  The reads and the requests to the remote up to that point finish first, and the events sent
  before the cancel are still delivered. A call relayed to the service process runs to its end
  once relayed.
