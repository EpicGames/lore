---
type: breaking
---

- `lore-revision`: `lore clone --vfs swfs`, and `lore sync` on an SWFS instance, return without
  downloading the revision's tree or its file content, as a FUSE instance's do. The mount loads a
  directory when something first lists it and fetches a file's content when something first
  reads it, and keeps both in the store. A clone or a sync takes time that follows the size of
  the change, not of the repository. An SWFS instance is no longer fully readable offline straight
  after a clone: a read of content that nothing has read yet needs the remote. Where the remote
  can't be reached, the mount serves such a file as zeros, as it serves one whose content its
  store evicted, and `lore service status` lists the error. A script that needs every file local
  clones an on-disk instance.
- `lore-revision`: `lore clone --vfs swfs --root-file` and `lore sync --root-file` on an SWFS
  instance fail with "Unable to restrict cloning to a dependency set on a provider that holds
  whole revisions", or the same for a sync, as on a FUSE instance. A clone restricted to a
  dependency set succeeded on SWFS before. Use a view filter to leave paths out of the working
  tree, or clone an on-disk instance for a dependency set. An SWFS instance that such a clone made
  with an earlier release keeps working, and keeps the paths it left out.
- `lore-revision`: `lore sync` on an SWFS instance refuses, keeps, overwrites or resets local
  changes by the rules a FUSE instance follows. A sync that would replace a local change names
  each path it refuses before it changes anything.
