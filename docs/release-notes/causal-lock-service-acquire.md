---
type: feature
---

- `lore-server`: Lore Server serves `lore.lock.v1.CausalLockService` wherever it has a causal lock
  store, through its `Acquire` stream: one acquisition locks a set of unmergeable files for a branch
  the caller can push to, all judged against the branch's latest revision when the stream opens, and
  against the locks the original lock service holds on each file's path for a branch in the stream's
  scope. Each file is answered as granted, already held, contended, not in the branch or not
  unmergeable, and a file strict chain enforcement would deny is granted with that denial reported,
  whatever the repository's enforcement keys say. A stream that closes without confirming takes no
  lock, and a server shutting down ends its open acquisitions with retryable `UNAVAILABLE`,
  cancelling the reservations they haven't confirmed. A confirmed acquisition sends
  `resource_locked` for the locks it took, in several notifications for a large acquisition, and
  names a path too long for one notification by its start and the hash of the whole path.
  An `Open.owner` longer than 256 bytes is refused with `INVALID_ARGUMENT`, so that a
  notification, which carries the owner, stays within what a subscriber decodes. Acquisitions are
  counted in the `lore.causal_lock` metrics `acquire.*` and `advisory.allowed`.
  The service's other RPCs answer `UNIMPLEMENTED`.
- `lore-server`: the settings `[environment.config] causal_locks`, which tells clients through
  `lore.environment.v1.Config` to use the causal lock service and defaults to false, and the
  `[server.grpc_public_services.causal_lock_service]` block, whose `max_acquire_entries` (32,000
  by default), `max_acquire_streams` (64) and `acquire_idle_timeout_seconds` (60) bound each
  acquisition and how many run at once. An acquisition past `max_acquire_entries` is refused with
  the cap named, so a client splits it, and one past `max_acquire_streams` is refused as a throttle
  a client retries. A server with `causal_locks` on doesn't start without a causal lock store, or
  with the causal lock service disabled.
