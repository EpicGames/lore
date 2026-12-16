---
type: breaking
---

- `lore-client`: `lore shared-store list --include-instances true` lists a virtual instance with its VFS, `swfs` or
  `fuse`, after its path. If the Lore service runs the command, as a service that is already running does, the listing
  also says whether the instance is mounted, `(mounted)` or `(not mounted)`. Otherwise the listing says
  `(mount unknown)`. It says the same if the service's start failed to set up its record of mounts. The line of an
  ordinary instance doesn't change while Lore can read the instance's VFS. An instance whose VFS can't be read is still
  listed, with `(vfs unreadable)` after its path, and a warning gives the reason, as in `lore repository instance list`.
  An ordinary instance is listed that way too while the external root is unavailable or a move of it hasn't finished. A
  script that reads the rest of an instance's line as its path reads these words there: read the path from `--json`.
  With `--json`, each store carries `instanceVfsTypes` and `instanceMountStates`, with one value for each instance in
  the order of `instanceIds` and `instancePaths`. They take the same set of values, with the same meanings, as `vfsType`
  and `mountState` in `lore repository instance list --json`. The listing now examines the path of each ordinary
  instance: one whose directory is gone reads `unknown` in `instanceVfsTypes`, and its line doesn't change. Nothing
  bounds how long that takes, so a path on a file system that doesn't answer holds the listing up. Where the Lore
  service runs the listing, each listing held up this way keeps one of the service's file I/O threads until the path
  answers.
- `lore-capi`: `lore_shared_store_list_item_t` gains two arrays after its existing fields, so the struct is larger. The
  arrays are `instance_vfs_types`, of `lore_repository_instance_vfs_t`, and `instance_mount_states`, of
  `lore_repository_instance_mount_state_t`. Each holds one element for each instance, in the order of `instance_ids`.
  The `LORE_EVENT_SHARED_STORE_LIST` event of `lore_shared_store_list` and of `lore_shared_store_list_async` carries
  them. The larger struct breaks a program that reads the `stores` array of that event and was built against an earlier
  `lore.h`. The items of `stores` now lie further apart, so such a program reads the first store, then wrong memory in
  place of every later one, whether or not it asks for instances. Nothing reports the mismatch at run time. Rebuild a
  program that calls either function against the new `lore.h`. The rebuilt program needs a library of this release or
  later: an earlier library lays the items out as before. A client and a service exchange the event, and refuse each
  other when only one of them is from this release, so upgrade them together, and stop a running Lore service with
  `lore service stop` after upgrading. To go back, downgrade the library, the client and the service together, and
  rebuild against the earlier `lore.h`. A later release can add values to either enum, so treat a value you don't know
  as unknown. With `include_instances` set, both functions now examine the path of each ordinary instance, with no time
  limit, so a call doesn't complete while the file system of such a path doesn't answer. Each `LORE_EVENT_LOG` warning
  about an instance whose VFS can't be read comes before the `LORE_EVENT_SHARED_STORE_LIST` event.
