---
type: fix
---

- `lore`: Fixed `lore revision info --delta` of a `Repin links onto branch <name>` revision,
  which `lore branch create` stores in a repository and the repositories it links, listing the
  previous revision's changes. It now lists the links the revision moved and the directories above
  them. `lore file info` of those directories also reports a new hash in that revision and in the
  next commit of what was staged, where it reported the hash from before the links moved.
