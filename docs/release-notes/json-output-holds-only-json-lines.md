---
type: fix
---

- `lore-client`: Fixed `--json` (`-j`) output mixing plain-text lines into the JSON. With `--json`, every
  line on stdout is one JSON event object, and log messages appear there only as `log` events.
  `lore layer list`, `lore link list`, `lore commit`, `lore revision amend` and
  `lore notification subscribe` no longer write their text lines there, and progress lines stay
  off stdout too. `lore link list --staged --json` writes its events as JSON. With or without
  `--json`, the argument-check messages, such as an odd number of `metadata set` arguments or a
  `lore clone` URL with no host name, the usage text `lore` prints when given no command, the
  `--branch-id` deprecation notice and the notices printed when a termination signal arrives go
  to stderr. `lore completions`, `lore logfile info`, `--help` and `--version` still write text.
