---
type: fix
---

- `lore`: Fixed the Lore service resetting connections on Windows when refusing a client from
  another build, so the client receives the refusal reason instead of a connection reset error.
