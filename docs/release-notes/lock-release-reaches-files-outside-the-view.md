---
type: breaking
---

- `lore-client`: Fixed `lore lock release <path>` keeping the lock on a file your view leaves out,
  while it printed nothing and exited with 0. It treats the file as any other you name, and doesn't
  need `--force`. A path your revision doesn't hold, such as a mistyped one, fails the command
  outside your view as it does inside, and no lock is released, where the command skipped such a
  path. Correct the path, or leave it out. Against a server that doesn't serve causal locks, name
  only files whose locks you hold: as inside your view, one lock that isn't held can keep the other
  files' locks held, and the command then says that the locks don't exist.
- `lore-client`: Fixed `lore lock release` skipping a file that's ignored and not in your revision
  without saying so. It lists such files under a heading of their own, before the files whose locks
  it released, and they don't fail the command. A script that reads the released files from the
  output reads those after `Lock released on files:`.
- `lore-client`: Fixed `lore lock release`, against a server that doesn't serve causal locks, saying
  that a path isn't in the repository where reading it failed. It fails with the error and exit
  status of that failure.
- `lore-capi`: `lore_lock_file_release` treats a named file the instance's view leaves out as any
  other, and reports a lock it released on one through `LORE_EVENT_LOCK_FILE_RELEASE`, where it sent
  `LORE_EVENT_FILTER_EXCLUDE` and released nothing. A path outside the view fails the call where one
  inside it does. Against a server that doesn't serve causal locks, a failed read of a named path
  completes the call with that failure's code, where it was `LORE_ERROR_CODE_INTERNAL`.
