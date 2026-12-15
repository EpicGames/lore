---
type: fix
---

- `lore-transport`: Fixed a connect or reconnect to a gRPC remote that accepts the connection and
  never answers its TLS handshake waiting without end. Establishing a gRPC connection now takes at
  most 10 seconds and otherwise fails as disconnected, which a reconnect retries and a first connect
  does not.
