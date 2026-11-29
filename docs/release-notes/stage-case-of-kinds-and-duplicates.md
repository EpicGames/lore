---
type: fix
---

- `lore-revision`: Fixed `lore stage` staging a file and a directory whose names differ only in
  case side by side on a case-sensitive file system, under every `--case` option. The stage now
  fails: neither can be merged into the other.
- `lore-revision`: Fixed `lore stage` of a tracked directory replaced by a file under another
  spelling of its name, or the reverse, staging the new kind under the working tree's spelling
  under `--case keep`, and succeeding under `--case error`. `--case keep` now stages it under the
  repository's spelling and renames it on disk, and `--case error` fails. Where the working tree
  holds the new kind under the repository's spelling and another, a stage given the path, or a
  path below it, merges the two as a stage of the directory above does: `--case keep` into the
  repository's spelling, `--case rename` into the other, and `--case error` fails. A directory the
  stage cannot read while it looks there for the other spellings fails the stage, naming the
  directory.
- `lore-revision`: Fixed `lore stage --case keep` of a directory listing a file under two
  spellings with the same content failing. The duplicate is dropped, as it is where the other
  spelling is given as the path to stage; with other content the stage fails. `--case rename`
  merges such files into the spelling it takes, where it used to fail.
