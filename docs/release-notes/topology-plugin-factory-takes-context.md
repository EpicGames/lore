---
type: breaking
---

- `lore-server`: a topology plugin factory's `create` takes a second argument, a
  `TopologyPluginContext` that holds `[topology] self_address`. A topology plugin compiled into a
  server binary adds the argument, and leaves the peer at that address out of its peers.
