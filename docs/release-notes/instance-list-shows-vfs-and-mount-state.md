---
type: breaking
---

- `lore-client`: `lore repository instance list` lists a virtual instance with its VFS, `swfs` or `fuse`, after its
  revision. If the Lore service runs the command, the listing also says whether the instance is mounted, `(mounted)` or
  `(not mounted)`. Otherwise the listing says `(mount unknown)`. It says the same if the service's start failed to set
  up its record of mounts. The line of an ordinary instance doesn't change. An instance whose VFS can't be read is
  still listed, with `(vfs unreadable)` after its revision, and a warning gives the reason. Lore sends one warning for
  each such instance. When the reason applies to the whole external root, for example while the root is unavailable,
  Lore sends one warning that gives the count of those instances. With `--json`, each entry carries `vfsType` and
  `mountState`. `vfsType` is `none` for an ordinary instance, and `unreadable` where the VFS can't be read. It's
  `unknown` where the instance's path is gone and nothing names a VFS for the instance, or where the registration
  names no instance.
- `lore-capi`: `lore_repository_instance_event_data_t` gains two fields after its existing ones, so the struct is
  larger. The fields are `vfs_type`, a `lore_repository_instance_vfs_t`, and `mount_state`, a
  `lore_repository_instance_mount_state_t`. The events of `lore_repository_instance_list` and
  `lore_repository_instance_prune` carry them. So do the events `lore_repository_clone` sends over a shared store for
  the registrations it removes. Rebuild a program that reads the event against the new `lore.h`. The rebuilt program
  needs a library of this release or later: an earlier library doesn't set the two fields, and the program would read
  values that mean nothing. A client and a service exchange the event, so upgrade them together. To go back, downgrade
  the library, the client and the service together, and rebuild against the earlier `lore.h`. A later release can add
  values to either enum, so treat a value you don't know as unknown.
