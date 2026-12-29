---
type: breaking
---

- `lore`: The events that report the paths a resolve of a merge, a cherry-pick or a revert marks
  resolved or unresolved now name directories as well as files. Marking conflicts resolved
  (`LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE`, `LORE_EVENT_CHERRY_PICK_RESOLVE_FILE`,
  `LORE_EVENT_REVERT_RESOLVE_FILE`) reports each directory that carries a conflict of its own once
  nothing below it is in conflict, and resolving taking "mine" or "theirs" sends the same events for
  each such directory above the conflicts it settles, though not for one it settles whole, holding
  no conflict below it, nor for one it deletes as it empties it. Resolving taking "mine" or "theirs"
  sends none of these events for the files it resolves, as before, though the documentation of
  those calls promised one for each file resolved: after such a resolve, a caller that tracks the
  open conflicts reads them again with `lore_repository_status`. Marking a file unresolved again
  (`LORE_EVENT_BRANCH_MERGE_UNRESOLVE_FILE`, `LORE_EVENT_CHERRY_PICK_UNRESOLVE_FILE`,
  `LORE_EVENT_REVERT_UNRESOLVE_FILE`) reports each such directory above it that it reopens. A caller
  that takes every path these events name for a file has to check the path's kind.
