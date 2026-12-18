---
type: feature
---

- `lore-transport`: The `LORE_QUIC_INFLIGHT_COMMAND_LIMIT` environment variable sets the most
  commands one QUIC storage connection holds queued or in flight, which bounds the memory a client
  holds for them while a server applies back pressure. A Lore server's `remote` store follows it
  too. Unset or blank, it is 10000, as before. A value of 0 is raised to 1, one above the largest
  limit supported is lowered to it, and one that isn't a whole number leaves the default;
  each logs a warning naming the variable.
