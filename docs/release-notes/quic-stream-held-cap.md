---
type: fix
---

- `lore-server`: Fixed a QUIC stream holding memory on the server without limit for data that
  could not yet be framed into messages. Each stream of the public endpoint has a cap on the bytes
  and on the chunks of that data, set by `unauthorized_stream_held_bytes_limit` and
  `unauthorized_stream_held_chunks_limit` while its connection is not authorized, and by
  `authorized_stream_held_bytes_limit` and `authorized_stream_held_chunks_limit` once it is, in
  `[server.quic]`. A stream over its cap makes the server close its connection, and the client
  reconnects. Each such close is logged at warning level and counted in
  `urc.quic.stream_handler.stream.held_over_cap`. The server refuses to start with a cap too low.
  The internal endpoint has no such cap.
