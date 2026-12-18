---
type: improvement
---

- `lore-server`: Each stream of a QUIC connection now gets an equal share of the connection's
  receive window: the window divided by `max_bidi_streams`. This prevents streams the server stops
  reading from starving the others. The default `transport_bits_per_second` rises to 1.5 Gibit/s on
  `[server.quic]` and 15 Gibit/s on `[server.quic_internal]`. These defaults raise each connection's
  combined send and receive windows to 38.4 MiB and 845 MiB, respectively, and can increase memory
  use per connection. On a server that sets its own `transport_bits_per_second` and allows more than
  four streams, each stream's window is smaller than before; raise the value to compensate. The
  server refuses to start when `max_bidi_streams` is 0 or the configured windows are out of range.
