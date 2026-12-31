---
type: feature
---

- `lore-server`: The `Lock` hook point also reports the locks taken through the causal lock service,
  which clients use where `causal_locks` is on. Each acquisition that confirms and grants new
  locks runs the hook once with their number, leaving out those the branch already held and those it
  moved from another branch. One that fails part way through its confirm reports the new locks it
  took. The context is that of the original lock service: the repository the request named, the
  holder branch, the user the locks are held for, the caller, the user agent and the correlation ID.
