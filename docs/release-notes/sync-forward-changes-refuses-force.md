---
type: breaking
---

- `lore-client`: `lore sync --forward-changes` is refused together with `--force`, as a usage
  error with exit status 2. The two ask for opposite things: `--forward-changes` keeps local
  changes and `--force` overwrites them, and on an ordinary clone `--force` won without saying so.
  Pass the one you mean. The help text of `--forward-changes` now describes what it does.
