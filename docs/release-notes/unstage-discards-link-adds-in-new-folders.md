---
type: fix
---

- `lore-revision`: Fixed `lore unstage .`, or `lore unstage` of a folder `lore link add` created,
  keeping the links added in it: the link stayed in `lore link list`, its files stayed on disk,
  and a later `lore link add` at the same path was refused. Each such link is now discarded as
  `lore unstage <mount>` discards it, and the folders it leaves empty go with it, so the next
  commit no longer records them as empty folders.
- `lore-revision`: Fixed `lore commit` recording a link with nothing to mount it, where the link
  was added and is no longer staged but `lore link list` still records it. The commit refuses it
  and names `lore --force unstage <mount>`, which drops such a link.
