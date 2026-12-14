---
type: fix
---

- `lore-revision`: Fixed a merge, cherry-pick, revert or restore deleting an unrelated file,
  folder or link of the parent when a link's pin added, removed or moved an entry directly in the
  folder the link mounts. A deleted link was left with source `/` and an empty mount, as was a
  link inside a folder that a file replaced. `lore link list` now names a link left behind this
  way, and `lore link remove` removes it. A commit refuses a link staged for deletion that is
  still recorded as a link.
- `lore-revision`: A cherry-pick or revert warns once for each link whose changes it doesn't apply,
  and refuses a revision that changes only content inside links.
- `lore-server`: A fast-forward merge on push is declined where it would change a linked
  repository.
