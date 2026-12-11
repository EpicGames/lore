---
type: fix
---

- `lore-revision`: Fixed `lore history --remote` listing no revisions and succeeding when the
  server can't be reached or refuses the request. It now fails with exit code 28 (disconnected),
  or the refusal's error code, also with `--branch` or `--revision`. Without a remote it fails
  with exit code 111 (no remote). `lore_revision_history` with `remote` set in
  `lore_global_args_t` fails the same way. A branch the remote doesn't hold still lists no
  revisions.
- `lore-client`: Fixed the `--json` output of `lore history`, `lore revision info`,
  `lore commit`, `lore revision amend`, `lore lock status` and `lore lock query` ending in a
  second complete event, from a server lookup made after the result.
