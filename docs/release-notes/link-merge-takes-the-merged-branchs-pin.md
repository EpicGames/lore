---
type: fix
---

- `lore-revision`: Fixed a branch merge bringing into a following link linked revisions the merged
  branch never pinned, or dropping ones it pins that the linked branch of the same name lacks. The
  merge now takes in the revision the merged branch pins; `lore branch merge start --link` still
  merges the linked branch's latest.
- `lore-revision`: Fixed a branch merge writing a needless merge revision into a linked repository
  when the merged branch's pin was just ahead of the link's pin.
- `lore-revision`: Fixed merges between linked branches made from other linked branches failing
  with "no common branch in their branch stacks".
