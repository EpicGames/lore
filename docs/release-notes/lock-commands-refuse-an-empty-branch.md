---
type: breaking
---

- `lore-client`: `lore lock acquire`, `status`, `query`, `release` and `renew` refuse an empty
  `--branch`, as a usage error with exit status 2 that names the option. An empty value, such as that
  of an unset variable in a script, counted as no `--branch`: `lore lock release --force` with no
  paths released every lock on the current branch, and `query` listed other branches' locks too.
  Leave the option out to name no branch. In the C API, an empty `branch` still names none.
