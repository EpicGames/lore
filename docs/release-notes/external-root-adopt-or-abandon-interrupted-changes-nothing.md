---
type: breaking
---

- `lore-client`: When Ctrl-C or a termination signal arrives after
  `lore service set-external-directory --adopt` or `--abandon` has stopped the Lore service and
  before the adopt or abandon is ready to write, the command exits with status 33 (cancelled) and
  adopts or abandons nothing, though it may first have finished or undone an earlier interrupted
  move. Before, it went on to finish and exited with 0, unless it was waiting for a shared store.
  Once the adopt or abandon is ready to write, it runs to its end. A script treats status 33 as
  not done and runs the command again.
