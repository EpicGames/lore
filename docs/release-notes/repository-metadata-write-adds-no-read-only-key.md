---
type: fix
---

- `lore-server`: Fixed a repository metadata write adding a read-only key the stored metadata
  lacks, including a write that expects no stored metadata. A write that adds the name, default
  branch, default branch name, creator or created key is refused with `invalid_argument` and
  changes nothing, as one that changes or removes such a key already was.
