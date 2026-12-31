---
type: breaking
---

- `lore-server`: the lock service answers a call its DynamoDB lock table can't serve, because the
  table can't be reached, doesn't answer in time or fails on its side, with the retryable
  `UNAVAILABLE` once the store's retries run out, where it answered `RESOURCE_EXHAUSTED`. A
  throttled table still answers `RESOURCE_EXHAUSTED`, and any other failure `INTERNAL`. The
  `UNAVAILABLE` carries a `google.rpc.ErrorInfo` whose reason is
  `ERROR_REASON_LOCK_STORE_UNAVAILABLE`, which tells it from one for another cause, such as a
  server shutting down.
- `lore-client`: a `lore lock` command that meets an unavailable lock store exits with code 34
  instead of 31 (slow down), through either lock service. It still exits with 28 (disconnected from
  the server) where the connection drops. A script that retries a lock command on exit code 31
  should retry it on 34 as well.
- `lore-capi`: the error code `LORE_ERROR_CODE_UNAVAILABLE`, 34, names a store the server needs
  that couldn't be reached, timed out or failed on its side. The lock calls fail with it where the
  server's lock store is unavailable.
