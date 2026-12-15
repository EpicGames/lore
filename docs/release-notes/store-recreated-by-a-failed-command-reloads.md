---
type: fix
---

- `lore-storage`: Fixed a long-running process, such as the service or an application using the
  library, serving the content of a deleted store directory after the directory was recreated, when
  the command that recreated it did not lock the store: another process held it, the lock file
  could not be opened, or the command failed. The next command reloads the store, and other
  processes reload it too. A command waiting to lock a store directory it recreated stops when
  cancelled, as at any other wait for the lock, and leaves the reload to the next command.
