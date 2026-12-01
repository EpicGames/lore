---
type: improvement
---

- `lore-server`: The local immutable and mutable stores write at most 16 of their index groups' background flushes at
  once, so a push or read that touches every group no longer queues every group's index writes on the I/O pool
  together, one flush delay later, ahead of reads. Groups past the limit wait their turn in the order they became
  due, so their changes can stay unwritten past `flush_delay_seconds`. Flushes the server waits for, such as at
  shutdown, are not limited.
