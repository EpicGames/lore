---
type: feature
---

- `lore-capi`: `lore_revision_info` and `lore_revision_info_async` stop when their cancel token is
  cancelled while they run in the calling process: while they wait for another call or process to
  let go of the instance or of one of its stores, while they wait for the connection to the remote
  to be established as they open the instance or before they look up a revision or a branch on
  the remote, while they resolve a revision or a branch's latest, or before the next change they
  report, and complete with `LORE_ERROR_CODE_CANCELLED`. A connect they waited for runs to its end,
  and a later call takes the connection it established. The reads and the requests to the remote
  up to that point finish first, and the events sent before the cancel are still delivered. A call
  relayed to the service process runs to its end once relayed.
- `lore-capi`: A call that opens an instance with no identity, while the process holds no connection
  to its remote, no longer delivers what Lore logs while it connects as `LORE_EVENT_LOG` events.
  Those lines go to the log file only.
