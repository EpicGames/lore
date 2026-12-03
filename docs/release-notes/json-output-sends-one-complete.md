---
type: fix
---

- `lore-client`: Fixed `--json` output of `lore revision history`, `lore revision info`,
  `lore commit`, `lore revision amend`, `lore lock status` and `lore lock query` ending with
  extra events from looking up user names: `authUserInfo` and `complete` online, `log` and
  `complete` offline. Each now sends one `complete`.
