---
type: breaking
---

- `lore-server`: the counter of scope creates, renames, archives, restores and purges is
  `lore.causal_lock.scope.lifecycle`, among the causal lock store's metrics, in place of
  `lore.repository.v1.repository_service.scope.lifecycle`, with the same `verb` attribute. Update
  dashboards and alerts that read the old name.
