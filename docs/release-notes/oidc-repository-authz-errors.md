---
type: fix
---

- `lore-transport`: Fixed `lore repository rename` and `lore repository delete` over OIDC, and
  scope commands over either auth path, reporting `Not authenticated` (exit code 16) instead of
  `Not authorized` (exit code 17) when the caller has no access to the target repository.
