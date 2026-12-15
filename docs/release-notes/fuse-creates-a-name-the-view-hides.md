---
type: fix
---

- `lore-revision`: Fixed creating a file, directory or symlink, or renaming a file, at a path the view excludes on a FUSE instance, where the revision holds that path: it failed with `File exists`, though `stat` answered that nothing was there, so `mkdir -p` and builds writing below an excluded directory failed. What you write now takes the place of what the revision holds there, and a directory made so is listed, with what the view excludes below it still hidden, also after a remount once you have written into it.
