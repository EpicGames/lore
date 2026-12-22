---
type: fix
---

- `lore-revision`: Fixed the tree part of a prefetch ending while node block reads it had started
  were still running, when a failed read stopped it, or, for the prefetch a virtual instance runs in
  the background, a newer revision of the instance. This affected `lore repository prefetch` without
  `--all`, and the background prefetch of a virtual instance, where `LORE_TREE_PREFETCH_DEPTH` names
  a depth or `all`. The prefetch now ends, and logs its summary, once each read it started has
  finished, the store writes of blocks fetched from the remote included.
