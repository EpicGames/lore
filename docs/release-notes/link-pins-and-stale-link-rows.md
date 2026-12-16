---
type: fix
---

- `lore-server`: Fixed `lore push --fast-forward-merge` dropping a link's pin move when the linked
  revision changed nothing inside the link's mount, so the branch kept the old pin. A
  fast-forward merge on the server is now declined with exit code 41 where the push moves a link's
  pin, branch or flags. Run `lore sync` to merge locally, then `lore push`.
- `lore-revision`: Fixed `lore link list` failing with "Failed resolving link node" when the link
  registry kept a row for a link node that is gone and whose path can no longer be read. The
  listing warns, naming the linked repository and the node, and lists the other links.
- `lore-revision`: Fixed a commit refusing to drop a link outside the walked mount suggesting
  `lore link remove` with a path that isn't in the working tree. It names the link without the
  suggestion.
