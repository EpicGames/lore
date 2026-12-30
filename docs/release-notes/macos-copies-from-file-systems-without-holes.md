---
type: fix
---

- `lore-io`: Fixed `lore service set-external-directory`, and `lore_storage_put_file` and
  `lore_storage_put_file_resolved` with `skip_holes`, failing on macOS with `Inappropriate ioctl
  for device` where they read from a file system that can't tell where a file's holes are, such as
  a tmpfs. They now read each file there whole, as a file without holes. A
  `lore_storage_get_file` that resumes a write on such a file system can keep what the temporary
  file already holds, rather than write it all again.
