---
type: improvement
---

- `lore-io`: On macOS, saving a store's info file or a configuration file such as
  `.lore/config.toml` no longer waits for the drive to write its cache to the disk, where the file
  system can order the writes without it. A crash or power loss still leaves each of these files
  with its old or its new contents, never part of them, but can lose a save made just before it.
  Saving the fallback credential store waits for the disk once rather than twice. Saves that
  promise to survive a power loss once they return, such as the records of the external directory
  and the store files `--sync-data` writes, still wait for the disk. On drives that order writes
  without emptying their cache, commands that save these files finish sooner.
