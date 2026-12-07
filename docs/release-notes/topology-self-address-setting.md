---
type: breaking
---

- `lore-server`: `[topology] self_address` names the server's own internal address as
  `address:port`, such as `10.0.0.5:41340`, `[fd00::1]:41340` or `lore-0.lore-headless:41340`.
  The `fixed` and Consul topologies leave the peer at that address and port out of the peer list,
  and a `composite` topology passes it to each of its sources. The `fixed` and Consul topologies
  require it: a server without it, or with a value that is not a valid `address:port`, stops at
  startup. It takes the place of `[topology.fixed] self_address` and
  `[plugins.consul] ignore_address`, which are removed and have no effect. Set
  `[topology] self_address`, for example through `LORE__TOPOLOGY__SELF_ADDRESS`, before upgrading;
  earlier servers ignore it.
