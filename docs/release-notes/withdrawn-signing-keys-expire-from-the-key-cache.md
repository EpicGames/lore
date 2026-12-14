---
type: fix
---

- `lore-server`: Fixed a server accepting tokens signed by a key its issuer had withdrawn until it
  restarted. The server fetches each issuer's key set again once it is older than the new
  `[server.auth.jwk] max_age_seconds` setting, 600 seconds by default, and refuses tokens signed by
  a key the issuer no longer lists. When the issuer can't be reached, the server logs a warning and
  keeps accepting the cached keys.
