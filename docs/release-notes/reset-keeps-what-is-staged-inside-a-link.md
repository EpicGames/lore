---
type: fix
---

- `lore-revision`: Fixed `lore reset` discarding edits staged inside a link. It refuses with exit
  code 3, naming the staged path, as it does outside a link; a staged file added inside a link
  exits 3 too, not 9.
- `lore-revision`: Fixed `lore reset` inside a link keeping the dirty markers of the files it
  restores and refusing a file added there when named, and `lore unstage` leaving a link with nothing staged
  at a new pin, which made `lore link update` fail. A link left with nothing staged or dirty goes
  back to the revision it is built on, and a file added there and unstaged stays on disk untracked.
- `lore-revision`: Fixed `lore reset` and `lore unstage` failing with exit code 17 on a link pin
  carried in from a linked repository the caller cannot read. They put the committed pin back
  without naming the link or the repository.
