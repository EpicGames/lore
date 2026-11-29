---
type: fix
---

- `lore-revision`: Fixed `lore stage --case rename` keeping the repository's spelling of a
  directory or a file, and merging the other spelling into it, where the working tree holds both
  on a case-sensitive file system and the repository's sorts last. The spelling that differs from the
  repository's is taken, wherever it sorts; where the repository holds neither, the last in
  byte order is.
- `lore-revision`: Fixed `lore stage` of paths that spell one directory in two cases, where the
  working tree holds both: they were rewritten onto one spelling, so a file under the other was
  skipped with `--force` or failed as an invalid path, and under `--case keep` a spelling the
  repository does not hold, or a third spelling the paths do not name, was left as it was.
  `--case error` now fails, naming both spellings, forced or not. `--case keep` takes the
  repository's spelling and `--case rename` the last in byte order of the spellings that differ
  from it, and where the repository holds none both take the last in byte order; each merges
  every other spelling into it on disk and stages every file given below it, at every level of
  the path, as a stage of the whole tree with `--scan` does.
- `lore-revision`: Fixed `lore stage` of a new file given below a directory the repository holds
  nothing at, or holds under a spelling the working tree lacks, where the working tree holds that
  directory under the given spelling and another with the file below the other, failing as an
  invalid path. `--case keep` now takes the repository's spelling where it holds one, and
  `--case rename` the last spelling in byte order other than the repository's; where the
  repository holds nothing there, both take the last in byte order. Each merges the other
  spellings into it on disk and stages the file there; `--case error` still fails.
- `lore-revision`: Fixed `lore stage` of a directory given as a path, beside a path below another
  spelling of it or below another spelling of its parent that holds it under two spellings, or
  alone below a spelling of its parent the working tree does not hold, leaving the other
  spelling's files unstaged on a case-sensitive file system, or failing as an invalid path.
  `--case keep` and `--case rename` now settle the directory as they settle one on the way to a
  path, merging every spelling into the one they take, and stage what a stage of the whole tree
  with `--scan` stages; `--case error` fails. A directory whose other spelling is a file fails
  the stage under every case option.
- `lore-revision`: Fixed `lore stage --dry-run` of nested directories held under two spellings
  each, on a case-sensitive file system, failing as an invalid path or leaving out a file the
  real run stages, where the file is reached only through the merges of two or more levels of
  spellings in turn. The dry run now reports what the real run stages.
- `lore-revision`: Fixed `lore stage --dry-run` reporting the files below a symbolic link that a
  merge of two spellings of a directory moves in from the other spelling, on a case-sensitive
  file system, and reporting a link to a file as a file. The dry run passes the link over, as the
  real run does.
