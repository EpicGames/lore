---
type: fix
---

- `lore-revision`: Fixed `lore link add` through a link that mounts a folder of its repository
  placing the new link at that repository's root, so a clone of the parent didn't show it and a
  clone of that repository showed it outside the folder. The link is added inside the folder.
- `lore-revision`: Fixed `lore link add` through a link leaving the new link unstaged where the
  view or ignore file left out its path below the linked repository's root, though it kept the
  path in the working tree.
- `lore-revision`: Fixed `lore link add` and `lore link reset` naming a link they overlap as
  `<mount>/<folder>/<path>` through a link that mounts a folder, rather than where the working tree
  shows it.
