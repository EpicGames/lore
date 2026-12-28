---
type: improvement
---

- `lore-revision`: `lore stage` of many files or directories given under another spelling of a
  tracked directory, under `--case keep` or `--case rename`, reads that directory a number of times
  that doesn't grow with the number of targets, rather than once for each target: once, and once
  more after each rename or merge to another spelling that may change what it holds, other than
  the stage's own settling of a directory name in it. 2,000 files take about 0.2 s rather than
  about 10 s.
