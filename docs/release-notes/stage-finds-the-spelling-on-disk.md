---
type: fix
---

- `lore-revision`: Fixed `lore stage` of a path given in a third spelling, where the working tree
  holds two other spellings on a case-sensitive file system, staging the tracked entry as
  deleted. Where one of the spellings is the repository's, `--case keep` merges the other into it,
  `--case rename` takes the other, and `--case error` fails; where neither is, the stage fails.
- `lore-revision`: Fixed `lore stage` dropping a file, and its dirty mark, that stands below
  another spelling of its directory, where the file is marked dirty or given in the repository's
  spelling of its directory. `--case keep` merges the other spelling into the repository's and
  stages the file, `--case rename` takes the other spelling, and `--case error` fails. Where the
  working tree holds three or more spellings, `--case rename` takes the last in byte order of
  those other than the repository's and merges every other spelling into it. The case option
  applies to such a directory, and to a directory the working tree holds under one other spelling
  than the repository's, even where the path below it turns out to be held nowhere, as a stage
  of the directory applies it: `--case keep` renames or merges the directory to the repository's
  spelling and stages the deletion, `--case rename` stages the deletion under the working tree's
  spelling, and `--case error` fails. Where `--case rename` takes the working tree's spelling of a
  directory on the way to a path, the stage also stages the directory's move, also for a path held
  nowhere, such as a forced target or a file marked added and deleted since, so that the next
  status reports no change of the directory. A file whose name differs only in case from a tracked
  directory is no spelling of that directory: a tracked file below it is staged as deleted. A
  directory the stage cannot read while it looks for another spelling fails the stage, naming the
  directory.
- `lore-revision`: Fixed `lore stage` staging a tracked file as deleted that stands below
  another spelling of a directory on its way, given as a target or marked dirty, also where the
  repository's spelling of the directory is there without it. The stage looks for another
  spelling of each directory on the way only once the file is found missing, reads each directory
  and resolves its spelling once per stage, and stages the file where the directories resolve to;
  `--case keep`, `--case rename` and `--case error` then apply as they do for a new file, a dry
  run staging the same.
- `lore-revision`: Fixed the error for a path held under several spellings printing
  `{find_path}` in place of the path.
