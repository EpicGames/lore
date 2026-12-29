---
type: feature
---

- `lore-proto`: the protocol defines a causal lock service, `lore.lock.v1`, and two notification
  events, `LatestAdvanced` and `ScopeChanged`, that clients and services can build against. Lore
  Server doesn't serve the service, publishes `ScopeChanged` and doesn't publish `LatestAdvanced`,
  and its environment reports `causal_locks` as false.
- `lore-revision`: the `NotificationSender` trait that a notification plugin implements has two
  methods that publish those events, `latest_advanced` and `scope_changed`. Each publishes nothing
  by default, so an existing plugin builds without changes, and Lore Server calls `scope_changed`
  alone.
