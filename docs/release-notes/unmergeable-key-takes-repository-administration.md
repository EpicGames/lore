---
type: breaking
---

- `lore-server`: Setting, changing or clearing the repository metadata key `unmergeable` takes a
  repository `owner` or `admin` beside write access, or write access alone on a server without
  authentication, on both repository services. A caller with write access alone is refused as
  for any write it may not make, and the write changes nothing; it still writes every other key
  as before. `lore repository metadata clear` without a key clears `unmergeable` too, so a caller
  with write access alone is refused it while the key is set. A write that changes `unmergeable`
  and leaves it held more than once, or holding a value that isn't text, is refused as an invalid
  argument. To change the list, have an owner or an admin of the repository with write access
  write it.
