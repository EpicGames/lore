---
type: improvement
---

- `lore-storage`: A server opens a new or sparsely written store with less file system work, and
  verifying or compacting such a store does less file system work too, unless the store's index
  directory is reached through a symbolic link. On Linux, opening an empty store with the server's
  index layout, then verifying, compacting, evicting and reloading its index, made 16,751 file
  system calls rather than 82,287. A load of the whole index records no bucket load latency sample
  (`load_bucket`) for the buckets it skips in groups without a directory.
