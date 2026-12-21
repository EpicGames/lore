---
type: feature
---

- `lore-client`: The global `--no-log-file` option, and `LORE_LOG_FILE` set to `0`, `false`, `no`
  or `off`, turn off the log file a `lore` command writes. What the command prints stays the same.
  A service that a command starts takes the variable from that command's environment.
  Fixed `--log-level` and `--debug` having no effect when the log file can't be created.
