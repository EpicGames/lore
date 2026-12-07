---
type: fix
---

- `lore-revision`: Fixed `lore branch merge` failing with `Node not found` (`Invalid path <directory>`)
  when the merged branch changes a file the view excludes, inside a directory the current branch
  deleted. The merge now takes the incoming file and recreates its directory in the merge, as it
  does for an out-of-view conflict anywhere else, and writes nothing the view excludes.
