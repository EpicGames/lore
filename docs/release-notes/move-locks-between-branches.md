---
type: feature
---

- `lore-client`: `lore lock acquire --from <branch> [paths]` moves the locks a branch holds for you to
  the current branch, or the one `--branch` names, with no moment at which another branch can take
  them. With paths it moves the lock on each, and acquires a file the branch holds no lock on. With
  none it moves every lock the branch holds for you in the current repository and takes no new lock:
  where one of them ends before it moves, the command moves the others and fails, naming its file.
  Each file is judged as any acquisition judges it, and one that isn't granted keeps its lock on the
  branch it is on. The command warns of a moved file whose edit stays on the other branch, where
  neither the file's chain latest nor the branch it moved to holds it. Both branches must be in one
  scope, and the server must serve causal locks.
- `lore-client`: a lock denied because you hold it on another branch of the scope names the command
  that moves it.
- `lore-client`: `lore branch create` and `lore branch switch` name each file whose uncommitted edit
  they carry and whose lock the branch you leave holds for you, with the command that moves it, or,
  where the branch you come to is in another scope, the command that locks the file there. They move
  no lock. They ask the server only where an edit was carried and it serves causal locks, and never
  with `--offline`, `--local` or `--dry-run`; a failure to ask doesn't fail the command.
- `lore-server`: the causal lock service's `Acquire` serves `Open.branch_from`. With
  `Open.moves_only`, which needs `Open.branch_from`, the stream takes no new lock, and names in
  `NotTaken.not_moved` each file whose lock that branch no longer held. A move sends
  `resource_unlocked` for the branch a lock left and `resource_locked` for the branch it came to, and
  is counted in `lore.causal_lock.lock.moved`, by whether the lock moved and whether it left an edit
  unconcluded.
