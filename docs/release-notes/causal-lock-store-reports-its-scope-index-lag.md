---
type: feature
---

- `lore-revision`: the `CausalLockStore` trait that a lock-store plugin implements has a
  `scope_index_lag` method, how long a write of an entry usually takes to show in the store's
  listing of a scope. A scope purge waits that long once it has cleared what the listing found,
  lists the scope again and clears what it finds, best effort, as the lag is a measured delay, not a
  bound. It answers zero by default, so an existing plugin builds without changes and its purge
  lists the scope once, as before. A plugin whose listing lags its writes answers that lag.
