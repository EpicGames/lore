---
type: fix
---

- `lore-revision`: Fixed the wait for the working tree's clock to move past the modification times
  that sync, clone, reset, restore, merge and a commit on a virtual instance record. The wait could
  stop reading the clock up to a millisecond before its limit, or after its first read on a coarse
  system timer. A file written just after the command could then keep its recorded time, and a
  later status could miss the change. The wait now reads the clock once more at its limit.
