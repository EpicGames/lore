---
type: improvement
---

- `lore-revision`: Updated the SWFS library. It works with `EpicVFS` 0.48.0, as the library
  before it did, so no driver update is needed. The files and directories of an SWFS instance
  now show a modification time: the time of the clone, or for a file a sync changed, the time of
  that sync, so a tool that compares times, such as an incremental build, sees a synced file as
  newer than what was built from it. A file a sync leaves unchanged keeps its time, and a file
  the user wrote keeps the time of that write once it is committed. These files showed
  1 January 1601 before, and a committed file a date two days later.
