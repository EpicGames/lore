---
type: fix
---

- `lore`: Fixed a command failing with a closed or reset connection (os error 10054 on Windows)
  instead of the Lore service's refusal where the service is of another build, so the message
  that says to stop the service with `lore service stop` now arrives.
