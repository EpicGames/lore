---
type: fix
---

- `lore-revision`: Fixed `lore push` failing with exit code 52 ("the remote branch has newer
  revisions than yours") after `lore link update` moved a link onto a revision that
  `lore push --fast-forward-merge` made in the linked repository. Committing the new pin no
  longer commits a revision in the linked repository, so the push goes through.
