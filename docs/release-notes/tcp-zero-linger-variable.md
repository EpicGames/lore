---
type: feature
---

- `lore-transport`: The `LORE_TCP_ZERO_LINGER` environment variable, set to `1`, or `true` in any
  letter case, has a process end the TCP connections of its gRPC channels with a reset, so their ports aren't left in
  `TIME_WAIT`. It's for test machines that run many short-lived `lore` processes against a local
  server, where the ports in `TIME_WAIT` run out, not for production. A Lore server's `remote`
  store follows it too. Unset, connections close as before.
