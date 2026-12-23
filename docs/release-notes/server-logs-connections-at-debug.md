---
type: improvement
---

- `lore-server`: The server logs each QUIC connection it accepts, each one its client closes, and
  the correlation id a urc/0.2 client sets for its connection at debug rather than info, so a
  server logging at info writes no line for a connection its client opens and closes normally.
