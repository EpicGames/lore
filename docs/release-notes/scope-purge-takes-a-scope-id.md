---
type: breaking
---

- `lore-client`: `lore scope purge` takes the scope's ID alone, as `lore scope purge <id>`. A name
  fails with invalid arguments (exit code 3) before any request. A script that purges by name looks
  the ID up first with `lore scope info <name>`.
- `lore`: `lore_scope_purge_args_t` carries the scope's ID in `id`, in place of `scope`, and
  `lore_scope_purge` fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS` for a value that isn't a scope
  ID, before the remote is asked. An integration renames the field and passes the ID. The rename
  changes the messages a client sends the Lore service, so a client and a service refuse each
  other's commands (exit code 32) when only one of them is from this release, purge or not: upgrade
  them together, and stop a running Lore service with `lore service stop` after upgrading.
