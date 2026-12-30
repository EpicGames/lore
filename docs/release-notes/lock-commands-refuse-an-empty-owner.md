---
type: breaking
---

- `lore-client`: `lore lock release` and `lore lock query` refuse an empty `--owner`, as a usage
  error with exit status 2 that names the option, and so does the new `--owner` of
  `lore lock acquire`. An empty value, such as that of an unset variable in a script, counted as no
  `--owner`: `lore lock release --force` with no paths released every user's locks on the branch,
  and `query` listed every user's locks. Leave the option out to name no owner.
