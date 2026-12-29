---
type: feature
---

- `lore-server`: a server with a causal lock store reaps it and samples its item count for as long
  as it serves, every server of a deployment alike. The reaper releases, without concluding, each
  reservation its transaction never confirmed and each confirmed lock left past its lease, counted
  in `lore.causal_lock.lock.abandoned` and `lore.causal_lock.lock.expired`, with the repositories it
  couldn't sweep in `lore.causal_lock.reap.failed`. How long each expired lock was held is recorded
  in `lore.causal_lock.lock.hold_duration`, as `ended` `expired`. Each confirmed lock it releases is
  announced by the `resource_unlocked` notification, in the shape the original lock service sends,
  in bounded batches: a sweep announces each batch of locks it releases on its own, for each holder
  branch and user, at most 1,024 locks and 1 MiB of encoded resources a notification, so one holder
  branch and user can get several. With `local` notifications each server announces only to its own
  subscribers, so a fleet whose servers share a causal lock table needs a notification plugin for
  subscribers to see the locks any server's reaper releases, as for every other announcement. The
  reaper leaves out a lock whose path neither the branch's latest revision nor the revision the lock
  was taken against gives, and, for each batch that leaves any out, logs a warning with how many. A
  reservation that was never confirmed sends nothing. The sampler sets
  `lore.causal_lock.latest.live_entries` to the store's item count. The `[lock_store]` settings
  `reap_interval_ms` and `sample_interval_ms`, ten minutes and a minute by default, set how often
  each runs. A lock-store plugin's causal lock store beside a `remote` mutable store, which lists no
  repository for the reaper to reap, refuses to start.
- `lore-aws`: with the DynamoDB causal lock store, `lore.causal_lock.latest.live_entries` can
  trail the table's item count by up to about seven hours at the default interval, and keeps its
  last value while the store can't read the count.
- `contrib/helm`: `backend.aws.causalLocksTable` names the causal lock store's DynamoDB table,
  which the chart writes as the AWS lock-store plugin's `causal_dynamodb_table`. Empty by default,
  which builds no causal lock store.
