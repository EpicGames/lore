---
type: breaking
---

- `lore-client`: `lore service set-external-directory` interrupted by Ctrl-C or a termination
  signal exits with status 33 (cancelled), where it exited with 255 (internal error), when the
  signal arrives before the command has stopped the Lore service, before the final switch of a
  move, or while the command waits for a shared store to recover an earlier interrupted move or to
  adopt a root. What it leaves is as before: nothing changed, the move undone, or the earlier
  interrupted move kept for recovery. A script that takes 255 from this command for an
  interruption checks for 33.
