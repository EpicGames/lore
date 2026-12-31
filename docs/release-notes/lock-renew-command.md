---
type: feature
---

- `lore-client`: `lore lock renew [paths]` renews the locks the current branch, or the one
  `--branch` names, holds for you, so that each lasts another seven days. With no paths it renews
  every lock the branch holds for you in the current repository; a lock in a repository it links is
  renewed by its path. Files outside your view are renewed too. A path that's ignored and not in
  your revision, such as a build output a pattern matches, is left out and named. With `--force` it
  fails the command, as any other path your revision doesn't hold does. It prints when each lock now
  expires. Where the branch doesn't hold a file's lock for you, it renews the others, names that
  file and exits with 91. With no paths it can't name a lock that had already gone, such as one that
  expired. On its branch, nothing else renews a lock taken from a server that serves causal locks:
  one that isn't renewed expires seven days after it was taken. Moving it to another branch with
  `lore lock acquire --from` starts the seven days again. `lore lock renew` needs a server that
  serves causal locks, and exits with 3 on another.
- `lore-capi`: `lore_lock_file_renew` and `lore_lock_file_renew_async` renew locks the same way.
  `LORE_EVENT_LOCK_FILE_RENEW_BEGIN` and `LORE_EVENT_LOCK_FILE_RENEW` report the locks renewed, each
  with its new expiry, `LORE_EVENT_LOCK_FILE_NOT_RENEWED` each file whose lock the branch doesn't
  hold for the caller, and `LORE_EVENT_FILTER_EXCLUDE` each path left out.
- `lore-server`: the original lock service's `Unlock` of a lock that doesn't exist answers
  `NOT_FOUND` with "the lock isn't held for the caller", where it said "lock does not exist".
