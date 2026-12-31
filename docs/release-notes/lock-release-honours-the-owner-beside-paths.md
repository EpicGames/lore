---
type: breaking
---

- `lore-client`: Fixed `lore lock release <paths> --owner <user>` ignoring the owner, so that with
  `--force`, or by an `Owner` or `Admin` against a server that doesn't serve causal locks, it released
  the locks on the paths whoever held them, and otherwise your own. It releases only the locks that
  user holds, as `lore lock status` names the holder, and a file on which the user holds none counts
  as one without a lock. A script that relied on the release of other users' locks leaves `--owner`
  out, and so does one that names a user to a server without authentication, which by default
  records every lock as held by `<unknown>`. Against a server that serves causal locks, another
  user's locks need `--force`. Against one that doesn't, the command reads the locks before it
  releases them: a lock that passes to another user around that read can still be released, and one
  taken just before it can be missed.
- `lore-client`: `lore lock release <paths> --owner <user>` fails as invalid arguments, with exit
  status 3, before it releases any lock, where the server can look users up and no single user has
  that name and no user that ID. To release the locks of a user it no longer knows, name the paths
  without `--owner`, or run `lore lock release --force --owner <id>` with no paths, which releases
  every lock the branch holds for that ID.
- `lore-capi`: `lore_lock_file_release` honours `owner` and `owner_id` beside `paths` the same way,
  and completes with `LORE_ERROR_CODE_INVALID_ARGUMENTS` where the command fails for an owner it
  can't find. It doesn't look `owner_id` up.
