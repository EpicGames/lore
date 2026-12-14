---
type: fix
---

- `lore-transport`: Fixed a login, token exchange or user lookup that failed with an internal
  "operation was canceled" error when it followed a call whose connection to the auth or user
  service had dropped. A call after a dropped connection opens a new connection.
- `lore-transport`: Fixed a call that never left the client, because its connection closed first,
  failing with an internal error. It fails as disconnected, so a call that retries on a dropped
  connection retries it on a new connection.
