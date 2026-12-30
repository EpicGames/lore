---
type: breaking
---

- `lore-capi`: `lore_lock_file_acquire_args_t` gains `partial` and `override_indeterminate`, each
  `0` or `1`, and `owner`, and `lore_lock_file_release_args_t` gains `holder`, so both structures
  grow: recompile against the new `lore.h`, and zero the new fields for the earlier behaviour.
  Against a server that serves causal locks, a denial completes `lore_lock_file_acquire` with the
  new codes `LORE_ERROR_CODE_LOCK_CHAIN_BEHIND`, `LORE_ERROR_CODE_LOCK_CONTENTION` and
  `LORE_ERROR_CODE_LOCK_INDETERMINATE`, from a new block, 201 to 208, which the CLI also uses as its
  exit status, or with `LORE_ERROR_CODE_FILE_NOT_FOUND` for a file not on the branch and
  `LORE_ERROR_CODE_INVALID_ARGUMENTS` for a file that isn't unmergeable. There, each file the call
  names, but one the view filter leaves out, gets one event: acquired or already held, as before, or
  the new `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED`, whose `lore_lock_file_not_acquired_event_data_t`
  carries the file's reason (`lore_lock_file_not_acquired_reason_t`), its error code, and the holder
  for contention or the chain latest and scope for a branch behind. A cancel ends the part being
  acquired without taking its locks only before its confirmation starts; a confirmation under way
  completes, and the cancel stops what the call has left to do after it. Either way the call keeps
  what earlier parts took. Through the original lock service, a call whose batch fails releases the
  locks the batches that succeeded took, and keeps the locks the caller held before the call, which
  sends the release events for the paths it releases, and sends no acquire event for any file.
- `lore`: `lore::lock::file_acquire_as_owner` is removed; set `owner` in the arguments of
  `lore::lock::file_acquire` instead.
- `lore-client`: Against a server that serves causal locks, `lore lock query` without `--path`
  lists only the current repository's locks, leaving out locks on files behind links, which their
  own repositories hold: without `--branch` those of every branch in the current branch's scope,
  rather than every branch's, and with `--branch` those that branch holds. With `--path`, the path
  is followed through its links, and the file's lock is reported wherever its scope holds it:
  whichever branch holds it without `--branch`, and only where the branch holds it with `--branch`.
- `lore-client`: A forced release, `lore lock release --force`, that releases any lock ends with a
  line giving how many it released, through the original lock service too, so a script that reads
  the released paths from its output skips that line. Against a server that serves causal locks, a
  forced release of the caller's own locks needs only that the caller holds them, and one of another
  user's locks, or with `--holder`, needs a repository `Owner` or `Admin`. On a server without
  authentication, which records every caller as one user, every lock counts as the caller's own.
  With paths, a lock of the caller's that another branch or user takes while the release runs stays
  held, left out of "Lock released on files:" and of the "Released N lock(s)" count. Without paths,
  or with `--holder`, it releases only the current repository's locks, not those in the repositories
  it links.
