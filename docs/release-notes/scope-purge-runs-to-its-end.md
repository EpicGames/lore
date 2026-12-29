---
type: improvement
---

- `lore-server`: a scope purge runs to its end once it has started, whether or not its request
  still waits for it, so a purge in a repository with many branches completes past the server's
  request timeout. A command that stops waiting first fails without the purge's outcome, and
  `lore scope info <id>` reports that the scope isn't found once the purge is done. A purge of the
  scope sent to the same server while the purge runs waits for it and answers its outcome, rather
  than scanning and clearing the scope a second time. A server runs at most 16 purges at once, and
  refuses a purge of another scope past that with `RESOURCE_EXHAUSTED`, which leaves the scope as it
  is and which `lore scope purge` retries with backoff for up to about nine minutes.
- `lore-server`: a scope purge refused without removing the scope, such as by a live branch in the
  scope, logs "Scope purge ended without removing the scope" at INFO with the scope, the status code
  and its reason. It replaces the INFO line "Scope purge refused by a live branch in the scope": the
  branch moves from that line's `branch` field into the reason's text. A purge that fails on a
  server error logs the failure once, at WARN, and every line of a purge request names its scope in
  the request's span, `scope`.
