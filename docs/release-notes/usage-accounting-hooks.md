---
type: feature
---

- `lore-server`: Hooks can track how a server is used. Every hook context carries the client's
  user agent exactly as the client sent it. The new `HookContext::user_agent` accessor and
  `HookContextBuilder::user_agent` builder method provide access to this value. A server that
  forwards a `BranchCreate`, `BranchDelete`, `RepositoryCreate` or `Lock` request to a peer
  passes the client's user agent in an `on-behalf-of-user-agent` header so the peer's hooks see
  it. A request forwarded by a server running an earlier release carries none. The `BranchPush`
  post-handler sees the branch's latest revision before and after the push in the
  `previous_latest` and `new_latest` metadata keys. A new `Lock` hook point reports each
  acquisition that grants new locks. It reports once per branch granted those locks, with the
  `lock_count` and `caller` metadata keys. A new `StorageUsage` hook point reports each user's
  storage traffic per repository over `lore-storage/0.4` and `lore.storage.v1`: fragments
  retrieved, stored and copied, and bytes sent and received. It reports every
  `server.storage_usage_report_interval_seconds` and when the traffic ends. The interval
  defaults to `3600`; the server refuses to start with `0`. Both new points run post-handlers
  only. The metadata keys are public constants in `lore_server::hooks::context`.
- `lore-server`: The `command` hook accepts `Lock` and `StorageUsage` in `hook_points` and
  renders the user agent with a `{user_agent}` placeholder. At startup, it rejects a `pre` entry
  that names `Lock` or `StorageUsage`.
