---
type: breaking
---

- `lore-revision`: Fixed an instance over a shared store losing its current branch, current revision and staged state when another instance was registered at the same path, as when two containers each hold a checkout at `/workspace`. Creating or cloning an instance at a path removed every other instance registered there, and so did `lore branch switch` or `lore sync` in any instance that found the path holding another instance. The removed instance then failed to open with `anchor branch is missing`. Now only `lore repository instance prune` and `lore repository instance delete` remove an instance's registration. An instance replaced by `lore repository create --force` or by cloning again at its path stays listed, marked `(superseded)`, until you prune: add `lore repository instance prune` to automation that relied on the replacement to trim the list, only where the machine that prunes sees the path of every instance over the store.
- `lore`: `lore_repository_instance_list` now reports, with `stale` 2, an instance that a create or a clone at its path used to remove. `lore_repository_instance_prune` removes it.
