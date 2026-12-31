---
type: breaking
---

- `lore-client`: Fixed `lore lock acquire`, `lore lock status` and `lore lock query --path` leaving
  out a file without saying so, so that `acquire` seemed to have locked it and the others seemed to
  find it unlocked. They leave out a file outside your view, and one that's ignored and not in your
  revision, as before, and name each under a heading that says which of the two it is. The exit
  status is still 0. With `--force`, they leave out no file. The files left out come before those the
  command reports, so a script that reads files from the output of `acquire` or `status` starts at
  the heading of the files it wants, such as `Lock acquired on files:`,
  `Lock already owned on files:` or `Files locked for edit:`. `query --path` prints no
  `Locks found:` for a file it leaves out.
