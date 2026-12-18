---
type: breaking
---

- `lore-server`: A hook compiled into the server against its hook API may need changes to build.
  `HookPoint` gains the `Lock` and `StorageUsage` variants, so a hook that matches on it
  exhaustively stops compiling until it adds them. A hook whose `hook_points` returns
  `HookPoint::all()` starts receiving `Lock` and `StorageUsage` contexts, which carry no
  revision, and `StorageUsage` contexts carry no branch. Add the new arms, or narrow
  `hook_points`, and rebuild the hook.
