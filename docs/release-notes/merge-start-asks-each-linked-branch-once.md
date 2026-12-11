---
type: improvement
---

- `lore-revision`: `lore branch merge start`, with or without `--link` and when it resumes, and
  the merge a `lore sync` of a diverged branch starts, ask the remote once for each branch of each
  repository they read, not once per link and step. Merges of many links start faster, and the
  merge they start is unchanged.
