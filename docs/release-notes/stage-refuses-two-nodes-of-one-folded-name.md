---
type: fix
---

- `lore-revision`: Fixed a stage of a link mount, or of a directory holding one, staging the linked
  repository's files as files of the parent repository, where the parent's tree holds beside the
  mount another node whose name differs from it only in case, such as a directory `VENDOR` beside a
  link mounted at `vendor`. Under `--case keep` the mount was merged on disk into the other
  spelling, and under `--case rename` the tree took two entries spelled the same. A stage fails with
  an invalid-argument error naming both entries, under every `--case` option, where it reaches an
  entry on disk whose directory, whatever the entry's spelling, holds two nodes of the entry's name
  not marked deleted, and leaves the mount in place on disk. A path the stage names in the spelling
  of the node of its name Lore finds first is staged as before, unless the stage's paths spell a
  directory above it in two cases. An entry the view or the ignore rules exclude is left alone, and
  the rest of the stage proceeds, except where its exclusion would stage the delete of one of the
  two nodes: the whole stage then fails with the same error. The message recommends no `--case`
  option: one of the two entries is removed or renamed, and the change committed.
