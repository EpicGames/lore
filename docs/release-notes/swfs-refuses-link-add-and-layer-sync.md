---
type: breaking
---

- `lore-revision`: an SWFS instance serves a link as a FUSE instance does, from the link's node
  at the pin the instance stores, and no command writes a link's files. `lore link add` fails on
  an SWFS instance with "Unable to add a link on a provider that holds whole revisions", and
  `lore commit --link` with "Unable to commit a link alone", as on a FUSE instance; both succeeded
  on SWFS before. Add the link from an on-disk instance and sync the SWFS instance to the
  revision that holds it. A link the revision holds is still served, and `lore link update`,
  `lore link remove` and a reset of a link still work.
- `lore-revision`: `lore link remove` on an SWFS instance no longer refuses where you changed
  files below the link, and no longer removes them with `--force`: the link's own files go, and
  the files you edited or added below it stay as your local changes.
- `lore-revision`: `lore sync` fails on an SWFS instance that holds a layer, with "Unable to sync
  layers on a provider that holds whole revisions", and a commit of a layer with "Unable to commit
  a layer", as on a FUSE instance. `lore layer add` and `lore layer remove` still work. Use an
  on-disk instance for a working tree with layers.
