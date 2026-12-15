---
type: feature
---

- `lore-capi`: `lore_revision_info` and `lore_revision_info_async` stop when their cancel token is
  cancelled while they run in the calling process: while they wait for another call or process to
  let go of the instance or of one of its stores, while they wait for the connection to the remote
  to be established as they open the instance or before they look up a revision or a branch on the
  remote, while a lookup on the remote waits to be sent again after the remote asked it to slow
  down, while a reconnect waits for another reconnect or between its connect attempts, while they
  resolve a revision or a branch's latest, or before the next change they report, and complete with
  `LORE_ERROR_CODE_CANCELLED`. A connect they waited for runs to its end, and a later call takes the
  connection it established. The reads, the requests to the remote up to that point, a connect
  attempt in flight, which ends within 10 seconds, the request sent again on the connection it
  makes, and the other requests of the same kind already under way to that remote finish first.
  The events sent before the cancel are still delivered. A call relayed to the service process runs
  to its end once relayed.
- `lore-capi`: A call that opens an instance with no identity, while the process holds no connection
  to its remote, no longer delivers what Lore logs while it connects as `LORE_EVENT_LOG` events.
  Those lines go to the log file only.
