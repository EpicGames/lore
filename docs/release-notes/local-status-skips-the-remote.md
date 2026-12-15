---
type: fix
---

- `lore-revision`: Fixed `lore --local status` and `lore --local repository status` waiting on the
  remote for the branch's latest revision. With `--local`, and in `lore_repository_status` calls
  that set `local`, the status doesn't ask the remote for it, and reports the remote revision as
  unknown and the remote as unavailable, as `--offline` does. Reads the local store can't answer,
  such as fragments or branch metadata it lacks, and the identity lookup where none is configured,
  still reach the remote.
