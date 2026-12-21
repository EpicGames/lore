---
type: breaking
---

- `lore-server`: the lock service answers a call its DynamoDB lock table can't serve, because the
  table can't be reached, doesn't answer in time or fails on its side, with the retryable
  `UNAVAILABLE` once the store's retries run out, where it answered `RESOURCE_EXHAUSTED`. A
  throttled table still answers `RESOURCE_EXHAUSTED`, and any other failure `INTERNAL`. A
  `lore lock` command that meets such a table now exits with code 28 (disconnected from the
  server) instead of 31 (slow down). A script that retries a lock command on exit code 31 should
  retry it on 28 as well.
- `lore-base`: the error code `LORE_ERROR_CODE_UNAVAILABLE`, 34, names a store the server needs
  that couldn't be reached, timed out or failed on its side.
