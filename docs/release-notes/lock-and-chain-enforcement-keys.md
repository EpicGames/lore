---
type: feature
---

- `lore-server`: A server reads the `conclude-on-behalf` action from a token's grants and from the
  auth service's permissions, and accepts it in `[server.auth] implicit_actions`. It names the
  permission to act for another user's lock, which a repository `owner` or `admin` also holds. No
  operation checks it yet. A server without `[server.auth]` grants it to no caller.
- `lore-client`: `lore repository info` shows `Lock enforcement` and `Chain enforcement`, `strict`
  or `advisory`, and its JSON output carries `lockEnforcement` and `chainEnforcement`.
