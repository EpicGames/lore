---
type: improvement
---

- `lore-transport`, `lore-server`: When a packet of a QUIC connection between a client and a server
  of this release is lost, the requests and responses that follow it on its stream are handled as
  soon as they arrive, rather than after the lost packet is sent again. A connection with a client
  or server of an earlier release works as before. A peer that marks the start of a request or
  response in the middle of another has its connection closed.
