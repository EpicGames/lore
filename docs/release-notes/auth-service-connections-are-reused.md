---
type: improvement
---

- `lore-server`: Permission checks, repository listings and repository registrations each reuse one
  connection to the service they call, where each permission check, repository listing, repository
  create, rename and delete dialed one of its own. A call looks the service's name up and makes a
  TLS handshake only when a connection is made, so a moment when the server's host can't resolve
  names fails only a call that needs a new connection. `[server.auth_service_client]` sets how the
  connections are made and kept open. A malformed `auth_url`, `user_url` or `repository_catalog_url`
  that the server uses now stops it at startup, where it used to fail each call that used it.
