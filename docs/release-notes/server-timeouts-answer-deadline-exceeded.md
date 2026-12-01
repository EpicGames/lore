---
type: breaking
---

- `lore-server`: The request handler timeout and the authorization timeout answer `DEADLINE_EXCEEDED` rather than
  `CANCELLED`, so `CANCELLED` means only that the client left or timed out. A request whose client leaves after the
  handler timeout has elapsed reports the timeout. The server logs `DEADLINE_EXCEEDED` as a server error, and no
  longer logs `CANCELLED` as one. Alerts and dashboards that count `CANCELLED` as a server error must count
  `DEADLINE_EXCEEDED` instead.
